use super::{Floor, MIN_FLOOR, back, floor, roomy, statvfs};

const GIB: u64 = 1024 * 1024 * 1024;

#[test]
fn the_floor_is_five_percent_of_the_volume_and_at_least_one_gib() {
    assert_eq!(floor(10 * GIB), MIN_FLOOR);
    assert_eq!(floor(20 * GIB), GIB);
    assert_eq!(floor(100 * GIB), 5 * GIB);
    assert_eq!(back(100 * GIB), 6 * GIB);
    assert_eq!(back(10 * GIB), GIB + GIB / 10);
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
