//! Cold metric files written and read back, and what does not read.

use super::{MetricFile, Writer};
use crate::metrics::cold::format::{ColdRow, Meta, Part, SeriesEntry, bloom_id};
use jiff::civil::date;
use std::path::{Path, PathBuf};

/// 2026-11-15 00:00 UTC.
const START: i64 = 1_795_132_800 - 5 * 86_400;

fn meta(part: Part) -> Meta {
    Meta {
        day: 20_261_115,
        project: 4,
        seq: 1,
        part,
    }
}

fn path(name: &str) -> PathBuf {
    let dir = crate::test_support::scratch(name);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("4.dmh")
}

fn row(i: i64) -> ColdRow {
    ColdRow {
        doc: 2,
        series: u64::try_from(i % 7).unwrap(),
        at: START + 60 * i,
        count: Some(1),
        sum: Some(f64::from(i32::try_from(i).unwrap())),
        buckets: Some(vec![0; 100]),
        ..ColdRow::default()
    }
}

/// Writes `n` rows in blocks of about `block` bytes, with two series and
/// a bounds document.
fn write(path: &Path, n: i64, block: usize, part: Part) -> Vec<ColdRow> {
    let mut w = Writer::create(path, 9, block).unwrap();
    if part == Part::Hours {
        for id in [1, 2] {
            let key = format!("series {id}").into_bytes();
            w.series(&SeriesEntry {
                id,
                noisy: false,
                key,
            })
            .unwrap();
        }
        w.bounds(1, &[5, 6]).unwrap();
    }
    let rows: Vec<ColdRow> = (0..n).map(row).collect();
    let name = bloom_id("requests");
    for r in &rows {
        w.push(r.clone(), Some(&name), &[bloom_id("route=a")])
            .unwrap();
    }
    w.finish(meta(part)).unwrap();
    rows
}

fn all(file: &mut MetricFile) -> Vec<ColdRow> {
    (0..file.footer.blocks.len())
        .flat_map(|i| file.block(i).unwrap())
        .collect()
}

#[test]
fn a_file_reads_back_as_written() {
    let path = path("metric-file-round");
    let rows = write(&path, 500, 4096, Part::Hours);
    let mut file = MetricFile::open(&path).unwrap();
    assert!(file.is(Part::Hours) && !file.is(Part::Minutes));
    assert!(file.footer.blocks.len() > 1, "small blocks");
    assert_eq!(file.footer.rows, 500);
    assert_eq!(all(&mut file), rows);
    let series = file.series().unwrap();
    assert_eq!(series.series.len(), 2);
    assert_eq!(series.bounds, vec![(1, vec![5, 6])]);
    file.belongs(date(2026, 11, 15), 4).unwrap();
    assert!(file.belongs(date(2026, 11, 16), 4).is_err());
    assert!(file.belongs(date(2026, 11, 15), 5).is_err());
}

#[test]
fn a_changed_byte_fails_its_frame_or_the_footer() {
    let path = path("metric-file-flip");
    write(&path, 200, 2048, Part::Minutes);
    let bytes = std::fs::read(&path).unwrap();
    let block = MetricFile::open(&path).unwrap().footer.blocks[1].frame;
    let mut flipped = bytes.clone();
    flipped[usize::try_from(block.offset).unwrap() + 3] ^= 1;
    std::fs::write(&path, &flipped).unwrap();
    let mut file = MetricFile::open(&path).unwrap();
    file.block(0).unwrap();
    assert!(file.block(1).is_err(), "the checksum catches it");
    let mut footer = bytes.clone();
    let at = footer.len() - 20;
    footer[at] ^= 1;
    std::fs::write(&path, &footer).unwrap();
    assert!(MetricFile::open(&path).is_err());
    std::fs::write(&path, &bytes[..bytes.len() - 1]).unwrap();
    assert!(MetricFile::open(&path).is_err(), "cut short");
    std::fs::write(&path, &bytes[..10]).unwrap();
    assert!(MetricFile::open(&path).is_err());
}

#[test]
fn rows_outside_the_day_do_not_belong() {
    let path = path("metric-file-outside");
    let mut w = Writer::create(&path, 9, 1 << 20).unwrap();
    let mut late = row(0);
    late.at = START + 86_400;
    w.push(late, None, &[]).unwrap();
    w.finish(meta(Part::Minutes)).unwrap();
    let file = MetricFile::open(&path).unwrap();
    assert!(file.belongs(date(2026, 11, 15), 4).is_err());
}

#[test]
fn what_a_writer_refuses() {
    let path = path("metric-file-refused");
    let w = Writer::create(&path, 9, 1 << 20).unwrap();
    assert!(
        w.finish(meta(Part::Minutes)).is_err(),
        "no row and no series"
    );
    std::fs::remove_file(&path).unwrap();
    let mut w = Writer::create(&path, 9, 1 << 20).unwrap();
    assert!(Writer::create(&path, 9, 1 << 20).is_err(), "it exists");
    w.push(row(0), None, &[]).unwrap();
    let e = SeriesEntry {
        id: 1,
        noisy: false,
        key: Vec::new(),
    };
    assert!(w.series(&e).is_err(), "a series after the rows");
    assert!(w.bounds(1, &[]).is_err(), "bounds after the rows");
}

#[test]
fn a_minute_file_with_series_does_not_read() {
    let path = path("metric-file-minutes-series");
    let mut w = Writer::create(&path, 9, 1 << 20).unwrap();
    let key = b"k".to_vec();
    w.series(&SeriesEntry {
        id: 1,
        noisy: false,
        key,
    })
    .unwrap();
    w.push(row(0), None, &[]).unwrap();
    w.finish(meta(Part::Minutes)).unwrap();
    assert!(MetricFile::open(&path).is_err());
}
