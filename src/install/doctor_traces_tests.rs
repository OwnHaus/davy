use super::*;
use crate::test_support::scratch;

const D: &str = "/var/lib/davy";

fn day(s: &str) -> Date {
    s.parse().unwrap()
}

#[test]
fn a_directory_without_spans_says_so() {
    let data = scratch("doctor-traces-none");
    assert_eq!(
        traces(&data, D, day("2026-12-05")),
        ok("traces", "no span is stored yet")
    );
}

#[test]
fn the_check_counts_the_days_their_size_and_the_running_writer() {
    let data = scratch("doctor-traces");
    let root = crate::traces::store::dir(&data);
    // Whole blocks, as the disk walk counts what files take. Files of
    // megabytes keep the shown size the same where a directory takes a
    // block of its own, as on ext4, and where it takes none, as on APFS.
    for (path, bytes) in [("2026-12-04/a", 8 << 20), ("2026-12-05/a", 4 << 20)] {
        let file = root.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, vec![0; bytes]).unwrap();
    }
    assert_eq!(
        traces(&data, D, day("2026-12-05")),
        ok(
            "traces",
            "2 days of spans take 12.6 MB; no trace writer runs on them"
        )
    );
    let _writer = pause::Gate::open(&root, pause::TRACE_WRITER).unwrap();
    std::fs::remove_dir_all(root.join("2026-12-05")).unwrap();
    assert_eq!(
        traces(&data, D, day("2026-12-05")),
        ok(
            "traces",
            "1 day of spans takes 8.4 MB; a trace writer runs on them"
        )
    );
}

#[tokio::test]
async fn doctor_runs_the_check() {
    let data = scratch("doctor-traces-run");
    let defaults = crate::retention::Defaults::default();
    let checks = super::super::checks(&data, defaults, crate::net::Reach::Any).await;
    assert!(checks.iter().any(|c| c.name == "traces"), "{checks:?}");
}

#[test]
fn the_check_reads_every_cold_block_and_warns_on_a_file_that_fails() {
    use crate::time::{DAY_NS, day_of, now_ns};
    let data = scratch("doctor-traces-cold");
    let root = crate::traces::store::dir(&data);
    let today = day_of(now_ns());
    let day = day_of(now_ns() - 10 * DAY_NS);
    cold::cold_day(&root, day, 30).unwrap();
    // The disk walk counts whole blocks, and a directory takes one of its
    // own on ext4 but none on APFS, so the size is taken as the walk
    // sees it: the checksums are what this test is about.
    let taken = |data: &Path| size(disk::measure(data, today).unwrap().trace_cold);
    assert_eq!(
        traces(&data, D, today),
        ok(
            "traces",
            format!(
                "1 day of spans takes 0 B hot and {} cold; no trace writer runs on them; 6 cold blocks in 2 files, every block's checksum matches",
                taken(&data)
            )
        )
    );

    let file = root
        .join("cold")
        .join(day.to_string())
        .join("1")
        .join("2.dsc");
    std::fs::write(&file, b"not a cold file at all").unwrap();
    assert_eq!(
        traces(&data, D, today),
        not_ok(
            "traces",
            Status::Warn,
            format!(
                "1 day of spans takes 0 B hot and {} cold; no trace writer runs on them; 3 cold blocks in 2 files, 1 file or block failed the check, and a trace read that reaches one says spans may be missing: {}: a cold span file of 22 bytes",
                taken(&data),
                file.display()
            ),
            "restore each file named from a backup, or delete it to drop its spans",
        )
    );
    std::fs::remove_dir_all(&data).unwrap();
}

#[test]
fn the_disk_check_warns_below_the_span_floor() {
    const GB: u64 = 1_000_000_000;
    let disk = || ok("disk", "31 GiB free");
    assert_eq!(span_floor(disk(), None), disk());
    assert_eq!(span_floor(disk(), Some((34 * GB, 1_000 * GB))), disk());
    assert_eq!(
        span_floor(disk(), Some((4 * GB, 100 * GB))),
        not_ok(
            "disk",
            Status::Warn,
            "31 GiB free, below the span floor of 5.0 GB of this volume, so spans are refused until 6.0 GB is free",
            "free 2.0 GB on the data volume or add disk to take spans again; errors and logs go on"
        )
    );
    let low = not_ok("disk", Status::Fail, "512 MiB free", "add disk");
    let checked = span_floor(low, Some((512 << 20, 20 * GB)));
    assert_eq!(checked.status, Status::Fail, "a failure stays a failure");
    assert_eq!(
        checked.fix.as_deref(),
        Some(
            "add disk; free 737 MB on the data volume or add disk to take spans again; errors and logs go on"
        )
    );
}
