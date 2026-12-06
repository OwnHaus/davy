use super::Keeper;

/// Span `i` of 600: it starts at `i` and takes `(i * 7) % 600`, so the
/// slowest are spread over the starts.
fn spans() -> impl DoubleEndedIterator<Item = (i64, u64, u32)> {
    (0..600u32).map(|i| (i64::from(i), u64::from(i * 7 % 600), i))
}

#[test]
fn a_keeper_answers_the_first_500_by_start_and_the_20_slowest_of_the_rest() {
    let mut k = Keeper::default();
    for (start, duration, i) in spans().rev() {
        k.push(start, duration, i);
    }
    assert_eq!(k.total(), 600);
    let (first, slowest) = k.split(20);
    assert_eq!(first, (0..500).collect::<Vec<u32>>());
    // Of 500..600, 514 takes 3598 % 600 = 598, 599 takes 4193 % 600 = 593.
    assert_eq!(
        slowest,
        [
            514, 599, 513, 598, 512, 597, 511, 596, 510, 595, 509, 594, 508, 593, 507, 592, 506,
            591, 505, 590
        ]
    );
}

#[test]
fn keepers_merged_keep_what_one_keeper_of_all_would() {
    let mut whole = Keeper::default();
    let (mut a, mut b) = (Keeper::default(), Keeper::default());
    for (start, duration, i) in spans() {
        whole.push(start, duration, i);
        if i % 2 == 0 { &mut a } else { &mut b }.push(start, duration, i);
    }
    a.merge(b);
    assert_eq!(a.total(), 600);
    let mut merged = a.items();
    let mut one = whole.items();
    merged.sort_unstable();
    one.sort_unstable();
    assert_eq!(merged, one);
    // The 500 first and the 520 slowest overall, 431 spans in both.
    assert_eq!(one.len(), 589);
}

#[test]
fn equal_durations_keep_the_earliest_whatever_the_order_offered() {
    let (mut up, mut down) = (Keeper::default(), Keeper::default());
    for i in 0..600u32 {
        up.push(i64::from(i), 1_000, i);
        down.push(i64::from(599 - i), 1_000, 599 - i);
    }
    let (_, up) = up.split(20);
    let (_, down) = down.split(20);
    assert_eq!(up, (500..520).collect::<Vec<u32>>());
    assert_eq!(down, up);
}

#[test]
fn a_lean_keeper_keeps_the_first_whole_whatever_is_merged_after() {
    let (mut a, mut b) = (Keeper::default(), Keeper::default());
    for (start, duration, i) in spans().rev() {
        // `b` takes every span, latest start first, so its first are
        // pushed out as earlier ones come.
        for k in if i % 3 == 0 {
            vec![&mut a, &mut b]
        } else {
            vec![&mut b]
        } {
            k.push(start, duration, (i, true));
            k.lean(|v| v.1 = false);
        }
    }
    a.merge(b);
    a.lean(|v| v.1 = false);
    for (_, _, (i, whole), first) in a.marked() {
        assert_eq!(whole, first, "span {i}");
    }
}
