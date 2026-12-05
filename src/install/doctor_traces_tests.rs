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
async fn doctor_runs_the_check_only_for_a_server_with_unstable_traces() {
    let data = scratch("doctor-traces-flag");
    let mut defaults = crate::retention::Defaults::default();
    for (traces, want) in [(None, false), (crate::retention::Days::new(14).ok(), true)] {
        defaults.traces = traces;
        let checks = super::super::checks(&data, defaults, crate::net::Reach::Any).await;
        let found = checks.iter().find(|c| c.name == "traces");
        assert_eq!(found.is_some(), want, "{checks:?}");
    }
}
