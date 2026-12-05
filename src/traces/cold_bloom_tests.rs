use super::{build, may_hold, sane_len};

/// Trace ids as some SDKs make them: a time in the first bytes, a counter
/// after it, so the halves are far from random.
fn id(n: u32) -> [u8; 16] {
    let mut id = [0; 16];
    id[..4].copy_from_slice(&0x6750_0000u32.to_be_bytes());
    id[12..].copy_from_slice(&n.to_be_bytes());
    id
}

#[test]
fn a_bloom_holds_every_id_put_in_with_two_bytes_each() {
    let mut ids: Vec<_> = (0..1000).map(id).collect();
    ids.extend((0..1000).map(id));
    let bloom = build(&mut ids);
    assert_eq!(bloom.len(), 2000, "repeats are counted once");
    assert!((0..1000).all(|n| may_hold(&bloom, &id(n))));
    assert_eq!(build(&mut vec![id(1)]).len(), 8, "one word at least");
    assert!(!may_hold(&[], &id(1)));
}

#[test]
fn a_bloom_lets_through_about_the_rate_its_formula_gives() {
    let bloom = build(&mut (0..10_000).map(id).collect());
    let through = (10_000..1_010_000)
        .filter(|&n| may_hold(&bloom, &id(n)))
        .count();
    // 16 bits and 11 hashes an id give 0.046% by the formula.
    assert_eq!(through, 461);
}

#[test]
fn a_bloom_length_must_be_whole_words_that_its_rows_could_need() {
    assert!(sane_len(8, 1));
    assert!(sane_len(8, 4));
    assert!(!sane_len(16, 4));
    assert!(sane_len(16, 5));
    assert!(!sane_len(0, 1));
    assert!(!sane_len(12, 10));
}
