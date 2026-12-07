use super::{Floor, back, floor, roomy, statvfs};

const GIB: u64 = 1024 * 1024 * 1024;
const GB: u64 = 1_000_000_000;

#[test]
fn the_floor_is_five_percent_of_the_volume_from_one_to_ten_gib() {
    // (volume, floor, spans taken again at)
    let cases = [
        (10 * GIB, GIB, GIB + GIB / 10),
        (20 * GIB, GIB, GIB + GIB / 5),
        (20 * GB, GIB, GIB + 200_000_000),
        (100 * GIB, 5 * GIB, 6 * GIB),
        (100 * GB, 5 * GB, 6 * GB),
        (200 * GIB, 10 * GIB, 12 * GIB),
        (1_000 * GB, 10 * GIB, 12 * GIB),
        (1 << 50, 10 * GIB, 12 * GIB),
    ];
    for (total, at, again) in cases {
        assert_eq!((floor(total), back(total)), (at, again), "volume {total}");
    }
}

#[test]
fn a_refusal_names_the_floor_of_the_volume_last_read() {
    let f = Floor::default();
    assert_eq!(
        f.refusal(),
        "free disk space on the data volume is below the span floor"
    );
    assert_eq!(f.read(30 * GIB, 1_000 * GB), None);
    assert_eq!(
        f.refusal(),
        "free disk space on the data volume fell below the span floor of 10.7 GB; spans are refused until 12.9 GB is free"
    );
    assert_eq!(f.read(0, 20 * GB), Some(true));
    assert_eq!(
        f.refusal(),
        "free disk space on the data volume fell below the span floor of 1.1 GB; spans are refused until 1.3 GB is free"
    );
}

#[test]
fn a_large_volume_with_tens_of_gib_free_takes_spans() {
    let f = Floor::default();
    let total = 1_000 * GB;
    // (free space, change reported, low after the reading)
    let readings = [
        (34 * GB, None, false),
        (10 * GIB, None, false),
        (10 * GIB - 1, Some(true), true),
        (12 * GIB - 1, None, true),
        (12 * GIB, Some(false), false),
    ];
    for (free, change, low) in readings {
        assert_eq!(f.read(free, total), change, "free {free}");
        assert_eq!(f.low(), low, "free {free}");
    }
}

#[test]
fn spans_stop_below_the_floor_and_start_again_one_percent_above_it() {
    let total = 100 * GIB;
    let f = Floor::default();
    // (free space, change reported, low after the reading)
    let readings = [
        (50 * GIB, None, false),
        (5 * GIB, None, false),
        (5 * GIB - 1, Some(true), true),
        (5 * GIB, None, true),
        (6 * GIB - 1, None, true),
        (6 * GIB, Some(false), false),
        (5 * GIB + 1, None, false),
        (0, Some(true), true),
    ];
    for (free, change, low) in readings {
        assert_eq!(f.read(free, total), change, "free {free}");
        assert_eq!(f.low(), low, "free {free}");
    }
}

#[test]
fn a_clone_sees_the_same_floor() {
    let f = Floor::default();
    let queue_side = f.clone();
    assert_eq!(f.read(0, 100 * GIB), Some(true));
    assert!(queue_side.low());
}

#[test]
fn reads_the_volume_of_a_directory() {
    let dir = crate::test_support::scratch("trace-floor");
    std::fs::create_dir_all(&dir).unwrap();
    let (free, total) = statvfs(&dir).unwrap();
    assert!(0 < total && free <= total, "free {free} of {total}");
    let f = Floor::default();
    assert_eq!(f.check(&dir, roomy).unwrap(), None);
    assert!(!f.low());
}
