use super::*;
use crate::{
    logs::store::cold::{Kind, layout},
    metrics::cold::{
        file::Writer,
        format::{ColdRow, Meta, Part, SeriesEntry},
    },
    test_support::scratch,
};
use jiff::civil::date;

const TODAY: Date = date(2026, 11, 20);

fn data(name: &str) -> std::path::PathBuf {
    let data = scratch(name);
    std::fs::create_dir_all(crate::metrics::writer::dir(&data).join("2026-11-19")).unwrap();
    data
}

#[test]
fn no_metric_directory_is_ok() {
    let data = scratch("doctor-metrics-none");
    assert_eq!(
        metrics(&data, "D", TODAY),
        ok(NAME, "no metric is stored yet")
    );
}

#[test]
fn days_of_their_own_and_no_cap_reached_are_ok() {
    let data = data("doctor-metrics-ok");
    assert_eq!(
        metrics(&data, "D", TODAY),
        ok(NAME, "every day of metrics is a directory of its own")
    );
}

#[cfg(unix)]
#[test]
fn a_symlink_in_place_of_a_day_warns() {
    let data = data("doctor-metrics-symlink");
    let root = crate::metrics::writer::dir(&data);
    std::os::unix::fs::symlink("/elsewhere", root.join("2026-11-18")).unwrap();
    let got = metrics(&data, "D", TODAY);
    assert_eq!(got.status, Status::Warn);
    assert!(
        got.detail.contains(r#""2026-11-18" is a symlink"#),
        "{got:?}"
    );
}

#[test]
fn a_streams_file_that_does_not_read_warns() {
    let data = data("doctor-metrics-streams");
    let file = saved::file(&crate::metrics::writer::dir(&data));
    std::fs::write(&file, b"not a stream state").unwrap();
    let got = metrics(&data, "D", TODAY);
    assert_eq!(got.status, Status::Warn);
    assert!(got.detail.contains("does not read"), "{got:?}");
    assert!(got.fix.unwrap().starts_with("remove "));
    let saved = crate::metrics::cumulative::Streams::default().save(
        &saved::Keys {
            streams: [1; 32],
            bounds: [2; 32],
        },
        7,
    );
    std::fs::write(&file, saved).unwrap();
    let got = metrics(&data, "D", TODAY);
    assert_eq!(got.status, Status::Ok, "{got:?}");
    assert!(got.detail.ends_with("; streams.bin reads"), "{got:?}");
}

#[test]
fn the_projects_at_their_series_cap_today_are_named() {
    let data = data("doctor-metrics-cap");
    let c = crate::store::open(&data).unwrap();
    let (shop, _) = crate::store::create_project(&c, "shop").unwrap();
    let (blog, _) = crate::store::create_project(&c, "blog").unwrap();
    let (quiet, _) = crate::store::create_project(&c, "quiet").unwrap();
    cap_store::set(&c, shop, Some(200)).unwrap();
    let day = |series, overflow| crate::metrics::cap::Day {
        series,
        overflow,
        ..Default::default()
    };
    let days = [
        (TODAY, shop, day(200, 0)),
        (TODAY, blog, day(10, 3)),
        (TODAY, quiet, day(199, 0)),
        (TODAY.yesterday().unwrap(), quiet, day(9_000, 9)),
    ];
    cap_store::write_days(&c, &days).unwrap();
    let got = metrics(&data, "D", TODAY);
    assert_eq!(got.status, Status::Warn);
    assert!(
        got.detail.ends_with(
            "at the series cap today, so new series fold into their overflow series: blog, shop"
        ),
        "{got:?}"
    );
    assert_eq!(
        got.fix.as_deref(),
        Some("davy project quota SLUG --data D --metric-series N raises a project's cap")
    );
}

#[test]
fn an_empty_streams_file_is_no_warning() {
    let data = data("doctor-metrics-streams-empty");
    let file = saved::file(&crate::metrics::writer::dir(&data));
    std::fs::write(&file, b"").unwrap();
    let got = metrics(&data, "D", TODAY);
    assert_eq!(got.status, Status::Ok, "{got:?}");
    assert!(got.detail.contains("streams.bin is empty"), "{got:?}");
}

#[cfg(unix)]
#[test]
fn a_streams_file_that_is_a_symlink_warns() {
    let data = data("doctor-metrics-streams-symlink");
    let root = crate::metrics::writer::dir(&data);
    std::fs::write(data.join("elsewhere"), b"").unwrap();
    std::os::unix::fs::symlink(data.join("elsewhere"), saved::file(&root)).unwrap();
    let got = metrics(&data, "D", TODAY);
    assert_eq!(got.status, Status::Warn, "{got:?}");
    assert!(got.detail.contains("does not read"), "{got:?}");
}

/// Writes a cold metric file of `part` for project 4 of 2026-11-19,
/// saying segment `seq`, into segment `under`, and gives its path.
fn cold_file(data: &Path, part: Part, seq: u32, under: u32) -> std::path::PathBuf {
    let root = crate::metrics::writer::dir(data);
    let (root, kind) = match part {
        Part::Hours => (root, Kind::MetricHours),
        Part::Minutes => (cold::minutes_root(&root), Kind::MetricMinutes),
    };
    let dir = layout::segment_dir(&root, date(2026, 11, 19), under);
    std::fs::create_dir_all(&dir).unwrap();
    let path = layout::file(kind, &dir, 4);
    let mut w = Writer::create(&path, 9, 512).unwrap();
    if part == Part::Hours {
        let key = b"k".to_vec();
        let e = SeriesEntry {
            id: 1,
            noisy: false,
            key,
        };
        w.series(&e).unwrap();
    }
    for i in 0..50 {
        let row = ColdRow {
            doc: 2,
            series: 1,
            at: 1_795_132_800 - 86_400 + 60 * i,
            count: Some(1),
            buckets: Some(vec![0; 40]),
            ..ColdRow::default()
        };
        w.push(row, None, &[]).unwrap();
    }
    let meta = Meta {
        day: 20_261_119,
        project: 4,
        seq,
        part,
    };
    w.finish(meta).unwrap();
    path
}

#[test]
fn cold_files_that_read_are_ok_and_a_cut_one_warns() {
    let data = data("doctor-metrics-cold");
    let hours = cold_file(&data, Part::Hours, 1, 1);
    let minutes = cold_file(&data, Part::Minutes, 1, 1);
    let got = metrics(&data, "D", TODAY);
    assert_eq!(got.status, Status::Ok, "{got:?}");
    assert!(
        got.detail
            .contains("in 1 hour file, every checksum matches"),
        "{got:?}"
    );
    assert!(
        got.detail
            .contains("in 1 minute file, every checksum matches"),
        "{got:?}"
    );
    for path in [hours, minutes] {
        let good = std::fs::read(&path).unwrap();
        std::fs::write(&path, &good[..good.len() - 3]).unwrap();
        let got = metrics(&data, "D", TODAY);
        assert_eq!(got.status, Status::Warn, "{got:?}");
        assert!(
            got.detail
                .contains("a metric read skips each and counts it"),
            "{got:?}"
        );
        std::fs::write(&path, good).unwrap();
    }
}

#[test]
fn a_cold_file_under_another_segment_or_part_warns() {
    let seq = data("doctor-metrics-cold-seq");
    cold_file(&seq, Part::Hours, 1, 2);
    let got = metrics(&seq, "D", TODAY);
    assert_eq!(got.status, Status::Warn, "{got:?}");
    assert!(got.detail.contains("under segment 2"), "{got:?}");
    let part = data("doctor-metrics-cold-part");
    let path = cold_file(&part, Part::Minutes, 1, 1);
    let root = crate::metrics::writer::dir(&part);
    let dir = layout::segment_dir(&root, date(2026, 11, 19), 1);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::rename(&path, layout::file(Kind::MetricHours, &dir, 4)).unwrap();
    let got = metrics(&part, "D", TODAY);
    assert_eq!(got.status, Status::Warn, "{got:?}");
    assert!(got.detail.contains("a file of another part"), "{got:?}");
}
