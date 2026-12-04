use super::{DOCS, Pipeline, by_day};
use jiff::civil::date;

#[test]
fn pipeline_weighs_the_last_documents_only() {
    let mut p = Pipeline::default();
    p.push(7);
    for _ in 0..DOCS {
        p.push(1);
    }
    assert_eq!(p.heap(), 10_000);
    p.push(5);
    assert_eq!(p.heap(), 10_004);
    p.clear();
    assert_eq!(p.heap(), 0);
}

#[test]
fn by_day_takes_open_days_first_and_keeps_order_within_a_day() {
    let (a, b, c) = (date(2026, 12, 2), date(2026, 12, 3), date(2026, 12, 4));
    let rows = vec![(c, 1), (a, 2), (b, 3), (c, 4), (a, 5), (b, 6)];
    let grouped = by_day(rows, |r| r.0, |d| d == c);
    let order: Vec<_> = grouped
        .iter()
        .map(|(d, rows)| (*d, rows.iter().map(|r| r.1).collect::<Vec<_>>()))
        .collect();
    assert_eq!(
        order,
        vec![(c, vec![1, 4]), (a, vec![2, 5]), (b, vec![3, 6])]
    );
}
