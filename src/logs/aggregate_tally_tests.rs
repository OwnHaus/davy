use super::{Key, Ranked, Tally, Top};

fn ranked(key: Key, count: u64, up_to: Option<u64>) -> Ranked {
    Ranked {
        key,
        count,
        up_to,
        buckets: Vec::new(),
    }
}

#[test]
fn below_the_cap_every_count_is_exact_and_ties_go_by_value() {
    let mut t = Tally::new(10, 0);
    for (v, n) in [("api", 5), ("worker", 3), ("search", 3), ("api", 2)] {
        t.add_text(v, 0, n);
    }
    t.add_missing(4);
    let text = |s: &str| Key::Text(s.into());
    assert_eq!(
        t.top(2, 17),
        Top {
            groups: vec![
                ranked(text("api"), 7, None),
                ranked(text("search"), 3, None),
            ],
            other: 3,
            missing: 4,
            distinct: Some(3),
            capped: None,
        }
    );
}

#[test]
fn each_value_keeps_its_own_buckets() {
    let mut t = Tally::new(10, 3);
    t.add_num(5, 0, 2);
    t.add_num(5, 2, 1);
    t.add_num(4, 1, 4);
    let top = t.top(5, 7);
    let buckets: Vec<(Key, Vec<u64>)> =
        top.groups.into_iter().map(|r| (r.key, r.buckets)).collect();
    assert_eq!(
        buckets,
        vec![(Key::Num(4), vec![0, 4, 0]), (Key::Num(5), vec![2, 0, 1])]
    );
}

/// Past the cap the half with the fewest logs goes, a value that comes
/// back starts at the highest count dropped, and no value with more logs
/// than that is lost.
#[test]
fn past_the_cap_counts_become_bounds_and_the_heavy_values_stay() {
    let mut t = Tally::new(4, 0);
    t.add_num(1, 0, 100);
    t.add_num(2, 0, 50);
    t.add_num(3, 0, 2);
    t.add_num(4, 0, 1);
    // A fifth value drops the half at or below the median: 3, 4 and 5.
    t.add_num(5, 0, 1);
    // 4 comes back at the floor of 2, the most of those dropped.
    t.add_num(4, 0, 3);
    assert_eq!(
        t.top(3, 157),
        Top {
            groups: vec![
                ranked(Key::Num(1), 100, None),
                ranked(Key::Num(2), 50, None),
                ranked(Key::Num(4), 3, Some(5)),
            ],
            other: 4,
            missing: 0,
            distinct: None,
            capped: Some(4),
        }
    );
}

#[test]
fn a_million_distinct_values_keep_the_tally_at_its_cap() {
    let mut t = Tally::new(1000, 0);
    for v in 0..1_000_000u64 {
        t.add_num(v, 0, 1);
        if v % 1000 == 0 {
            t.add_text("hot", 0, 10);
        }
        assert!(t.nums.entries.len() + t.texts.entries.len() <= 1000);
    }
    let top = t.top(1, 1_010_000);
    assert_eq!(top.groups[0].key, Key::Text("hot".into()));
    assert_eq!(top.groups[0].count, 10_000);
    assert_eq!(top.capped, Some(1000));
}

/// A value that came back after a drop ranks by the logs it was seen in,
/// not by its bound: one seen 3 times does not pass one seen 4000 times.
#[test]
fn past_the_cap_values_rank_by_their_counts_and_keep_their_bounds_aside() {
    let mut t = Tally::new(4, 0);
    for (v, n) in [(1, 4000), (2, 3999), (3, 3998), (4, 3997), (5, 1)] {
        t.add_num(v, 0, n);
    }
    t.add_num(6, 0, 3);
    assert_eq!(
        t.top(3, 4000 + 3999 + 3998 + 3997 + 1 + 3),
        Top {
            groups: vec![
                ranked(Key::Num(1), 4000, None),
                ranked(Key::Num(2), 3999, None),
                ranked(Key::Num(6), 3, Some(4001)),
            ],
            other: 7996,
            missing: 0,
            distinct: None,
            capped: Some(4),
        }
    );
}
