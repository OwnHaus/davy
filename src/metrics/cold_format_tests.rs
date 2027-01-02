//! The `DAVYMTRC` format: rows by column, series frames and heads.

use super::{
    ColdRow, Footer, Frame, HEAD, HEAD_LEN, MAGIC, MAX_FRAME_BYTES, MAX_SERIES_BYTES, Meta, Part,
    Series, SeriesEntry, VERSION, check_head, decode_rows, decode_series, encode_rows, head,
    put_bounds, put_series,
};

/// Rows with every value present in some and absent in others.
fn rows() -> Vec<ColdRow> {
    (0..40u64)
        .map(|i| {
            let on = |bit: u64| i & bit != 0;
            let f = |v: u64| f64::from(u32::try_from(v).unwrap()) / 4.0;
            ColdRow {
                doc: u8::try_from(1 + i % 5).unwrap(),
                series: i / 3,
                bounds: i % 2,
                at: 1_795_132_800 + 60 * i64::try_from(i).unwrap(),
                count: on(1).then_some(i),
                sum: on(2).then(|| f(i)),
                min: on(4).then(|| -f(i)),
                max: on(8).then(|| f(i * 2)),
                last: on(16).then(|| f(i) + 0.5),
                last_at: on(32).then_some(-7),
                writers: on(1).then_some(3),
                refused: on(4).then_some(i + 1),
                buckets: on(2).then(|| vec![1, 2, 3, u8::try_from(i).unwrap()]),
                exemplar: on(8).then(|| vec![9; usize::try_from(i).unwrap()]),
            }
        })
        .collect()
}

#[test]
fn rows_read_back_as_written() {
    let rows = rows();
    let raw = encode_rows(&rows);
    assert_eq!(decode_rows(&raw, 40).unwrap(), rows);
    assert!(decode_rows(&raw, 0).is_err(), "bytes left over");
    assert!(decode_rows(&raw, 41).is_err(), "rows past the bytes");
    assert!(decode_rows(&raw[..raw.len() - 1], 40).is_err());
}

#[test]
fn unknown_flags_do_not_read() {
    let rows = rows()[..1].to_vec();
    let mut raw = encode_rows(&rows);
    // One doc byte, then series, bounds and time of 8 bytes each.
    raw[1 + 24 + 1] |= 0x80;
    assert!(decode_rows(&raw, 1).is_err());
}

#[test]
fn series_and_bounds_read_back_as_written() {
    let mut raw = Vec::new();
    let e = SeriesEntry {
        id: 3,
        noisy: true,
        key: b"requests".to_vec(),
    };
    put_series(&mut raw, &e);
    put_bounds(&mut raw, 2, &[1, 2, 3]);
    let mut got = Series::default();
    decode_series(&raw, &mut got).unwrap();
    assert_eq!(got.series, vec![e]);
    assert_eq!(got.bounds, vec![(2, vec![1, 2, 3])]);
    raw[0] = 7;
    assert!(decode_series(&raw, &mut Series::default()).is_err());
    assert!(decode_series(&raw[1..5], &mut Series::default()).is_err());
}

#[test]
fn the_head_names_the_format_and_its_version() {
    let h = head();
    assert_eq!(&h[..8], &MAGIC);
    assert_eq!(check_head(&h).unwrap(), VERSION);
    let mut other = h;
    other[0] = b'X';
    assert!(check_head(&other).is_err());
    let mut newer = h;
    newer[8..HEAD_LEN].copy_from_slice(&(VERSION + 1).to_le_bytes());
    assert!(check_head(&newer).is_err());
    assert!(check_head(&h[..4]).is_err());
}

#[test]
fn a_series_entry_with_a_noisy_byte_past_one_does_not_read() {
    let mut raw = Vec::new();
    let e = SeriesEntry {
        id: 3,
        noisy: true,
        key: b"requests".to_vec(),
    };
    put_series(&mut raw, &e);
    // The tag, then the id of 8 bytes, then the noisy byte.
    raw[1 + 8] = 2;
    assert!(decode_series(&raw, &mut Series::default()).is_err());
}

/// A footer of `n` series frames of `raw` bytes each and no block.
fn series_footer(n: u64, raw: u32) -> (Footer, u64) {
    let series = (0..n)
        .map(|i| Frame {
            offset: HEAD + i,
            len: 1,
            raw,
            checksum: 0,
        })
        .collect();
    let footer = Footer {
        meta: Meta {
            day: 20_261_115,
            project: 4,
            seq: 1,
            part: Part::Hours,
        },
        rows: 0,
        min_at: 0,
        max_at: 0,
        series,
        blocks: Vec::new(),
    };
    (footer, HEAD + n)
}

#[test]
fn a_footer_of_empty_series_frames_or_too_many_bytes_does_not_read() {
    let (footer, end) = series_footer(3, 40);
    footer.check(end).unwrap();
    let (footer, end) = series_footer(1 << 20, 0);
    assert!(footer.check(end).is_err(), "frames that hold nothing");
    let n = MAX_SERIES_BYTES / u64::from(MAX_FRAME_BYTES) + 1;
    let (footer, end) = series_footer(n, MAX_FRAME_BYTES);
    assert!(footer.check(end).is_err(), "more than a file may hold");
}
