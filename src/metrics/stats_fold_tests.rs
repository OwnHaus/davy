use super::Fold;
use crate::metrics::{
    Kind,
    hist::{Grid, PIECES},
    read::{DAY, MINUTE, Matched, Refused},
    stats::{
        Agg, CELLS, GroupKey, MAX_GROUPS, NARROW, Pick, Plan,
        fixture::{DAY0, counter, explicit_hist},
    },
};

/// Steps that fill [`CELLS`] with [`MAX_GROUPS`], 10,000, groups.
const STEPS: i64 = CELLS / 10_000;

fn plan() -> Plan {
    Plan {
        from: DAY0,
        to: DAY0 + STEPS * MINUTE,
        step: Some(MINUTE),
        hours: false,
        minutes_from: DAY0,
    }
}

fn row(at: i64, sum: f64) -> Matched {
    Matched {
        series: 1,
        bounds: 0,
        at,
        row: counter(sum),
    }
}

#[test]
fn a_fold_of_the_most_groups_makes_cells_only_for_what_it_reads() {
    assert_eq!(
        usize::try_from(STEPS * 10_000).unwrap(),
        usize::try_from(CELLS).unwrap()
    );
    assert_eq!(MAX_GROUPS, 10_000);
    let mut fold = Fold::new(Agg::Sum, Kind::Counter, &plan());
    let groups = u32::try_from(MAX_GROUPS).unwrap();
    for g in 0..groups {
        let p = Pick {
            group: Some(g),
            overflow: false,
        };
        let at = DAY0 + i64::from(g) % STEPS * MINUTE;
        fold.add(g, p, &row(at, f64::from(g)), None, true)
            .expect("add");
    }
    assert_eq!(
        fold.made,
        2 * MAX_GROUPS,
        "one group and one step each, not {CELLS}"
    );
    let keys: Vec<GroupKey> = (0..groups).map(|g| vec![Some(g.to_string())]).collect();
    let s = fold.answer(&keys, 1);
    assert_eq!(s.groups.len(), 1);
    assert_eq!(s.groups[0].key, [Some((groups - 1).to_string())]);
    let other = s.other.expect("the rest as other");
    let total: f64 = (0..groups - 1).map(f64::from).sum();
    assert_eq!(other.total.map(|r| r.value), Some(total));
    assert_eq!(s.rows, u64::from(groups));
}

#[test]
fn a_row_outside_the_range_makes_no_cell() {
    let mut fold = Fold::new(Agg::Sum, Kind::Counter, &plan());
    let p = Pick {
        group: Some(0),
        overflow: true,
    };
    fold.add(0, p, &row(DAY0 - MINUTE, 1.0), None, true)
        .expect("add");
    fold.add(0, p, &row(DAY0 + STEPS * MINUTE, 1.0), None, true)
        .expect("add");
    assert_eq!(fold.made, 0);
    let s = fold.answer(&[vec![None]], 10);
    assert!(s.groups.is_empty() && s.other.is_none(), "no ghost group");
    assert_eq!((s.rows, s.overflow), (0, 0));
}

/// A histogram row at `at` with one value in each of `n` buckets, the
/// bounds of which are `0, 1, .. n - 2`.
fn spread(at: i64, n: u16) -> (Matched, Vec<f64>) {
    let bounds: Vec<f64> = (0..n - 1).map(f64::from).collect();
    let values: Vec<f64> = (0..n).map(|v| f64::from(v) - 0.5).collect();
    let row = explicit_hist(&values, &bounds);
    assert_eq!(row.buckets.len(), usize::from(n));
    let m = Matched {
        series: 1,
        bounds: 1,
        at,
        row,
    };
    (m, bounds)
}

fn group(g: u32) -> Pick {
    Pick {
        group: Some(g),
        overflow: false,
    }
}

#[test]
fn a_percentile_past_its_pieces_is_refused_not_answered_wrong() {
    let mut fold = Fold::new(Agg::P95, Kind::Histogram, &plan()).with_pieces(30);
    let (m, bounds) = spread(DAY0, 10);
    let grid = || Some(Grid::Explicit(&bounds));
    fold.add(1, group(0), &m, grid(), true).expect("20 of 30");
    assert_eq!(fold.pieces(), 20, "a step and a total, 10 each");
    let err = fold.add(2, group(1), &m, grid(), true).unwrap_err();
    let refused = err.downcast::<Refused>().expect("a refusal").to_string();
    assert_eq!(
        refused,
        format!("a percentile past 30 pieces of buckets: {NARROW}")
    );
}

#[test]
fn a_percentile_charges_only_the_pieces_it_holds() {
    // 400 days of 50 groups of 200 buckets, read whole: 4,000,000 pieces
    // read, of which 10,000 are held at once.
    let days = 400;
    let plan = Plan {
        from: DAY0 - days * DAY,
        to: DAY0,
        step: None,
        hours: true,
        minutes_from: DAY0,
    };
    let mut fold = Fold::new(Agg::P95, Kind::Histogram, &plan);
    for d in (0..days).rev() {
        let (m, bounds) = spread(plan.from + d * DAY, 200);
        for g in 0..50 {
            let grid = Some(Grid::Explicit(&bounds));
            fold.add(g, group(g), &m, grid, false)
                .expect("under the pieces");
        }
        fold.commit_day();
        assert_eq!(fold.pieces(), 50 * 200, "the same buckets each day");
    }
    assert!(usize::try_from(days).unwrap() * 50 * 200 > PIECES);
    let keys: Vec<GroupKey> = (0..50).map(|g| vec![Some(g.to_string())]).collect();
    let s = fold.answer(&keys, 50);
    assert_eq!((s.groups.len(), s.rows), (50, 400 * 50));
}

#[test]
fn a_dropped_day_gives_its_pieces_back() {
    let mut fold = Fold::new(Agg::P95, Kind::Histogram, &plan()).with_pieces(30);
    let (m, bounds) = spread(DAY0, 10);
    fold.add(1, group(0), &m, Some(Grid::Explicit(&bounds)), true)
        .expect("20 of 30");
    fold.drop_day();
    assert_eq!(fold.pieces(), 0);
    fold.add(1, group(0), &m, Some(Grid::Explicit(&bounds)), true)
        .expect("20 of 30 again");
}
