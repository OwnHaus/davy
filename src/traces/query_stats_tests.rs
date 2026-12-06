use super::{
    super::{
        cold::blocks_left,
        search_tests::{fixture, upload},
        stats_tally::{KeyRef, Tally},
    },
    By, Group, Sort, Stats, StatsQuery, answer, capped_at, stats, stats_for,
};
use crate::{
    logs::store::aggregate::Key,
    test_support::scratch,
    time::{DAY_NS, day_of, now_ns},
};
use std::{path::Path, time::Duration};

const MS: u64 = 1_000_000;

fn query(text: Option<&str>, by: By, sort: Sort, top: usize) -> StatsQuery {
    StatsQuery {
        project: None,
        since: 0,
        until: i64::MAX,
        text: text.map(str::to_owned),
        by,
        sort,
        top,
    }
}

/// A group as one line: value, count, errors, p50, p95, p99, longest and
/// total in nanoseconds.
fn line(g: &Group) -> String {
    let key = match &g.key {
        Key::Num(n) => n.to_string(),
        Key::Text(t) => t.to_string(),
    };
    let tail = match (g.up_to, g.partial) {
        (None, false) => String::new(),
        (up_to, partial) => format!(" up to {up_to:?} partial {partial}"),
    };
    format!(
        "{key} {} e{} {} {} {} {} {}{tail}",
        g.count, g.errors, g.p50, g.p95, g.p99, g.max, g.total
    )
}

/// What a call answers but the cold scan: total, groups, other, missing
/// and distinct.
fn summary(s: &Stats) -> (u64, Vec<String>, u64, u64, Option<u64>) {
    let groups = s.groups.iter().map(line).collect();
    (s.total, groups, s.other, s.missing, s.distinct)
}

type Summary = (u64, Vec<String>, u64, u64, Option<u64>);

/// What each call of the tier test answers under `root`.
fn answers(root: &Path) -> Vec<Summary> {
    let qs = [
        query(None, By::Service, Sort::P95, 2),
        query(None, By::Project, Sort::Count, 10),
        query(
            Some("status:error"),
            By::Attribute("user".into()),
            Sort::Count,
            10,
        ),
        query(
            Some("segment:true AND duration:>20ms"),
            By::Name,
            Sort::Count,
            10,
        ),
        query(Some("attributes.user:alice"), By::Op, Sort::Count, 10),
        query(None, By::Service, Sort::ErrorRate, 3),
        query(None, By::Service, Sort::Total, 1),
        query(Some("name:nothing"), By::Name, Sort::Count, 10),
    ];
    qs.iter()
        .map(|q| summary(&stats(root, q).unwrap()))
        .collect()
}

fn want(total: u64, groups: &[&str], other: u64, distinct: u64) -> Summary {
    let groups = groups.iter().map(|g| (*g).to_owned()).collect();
    (total, groups, other, 0, Some(distinct))
}

#[test]
fn stats_answer_the_same_in_hot_cold_and_uploaded_days() {
    let (root, mut state, mut r, day) = fixture("span-stats-tiers");
    let db = "db 10 e1 14975571 29949488 29949488 30000000 165000000";
    let web = "web 10 e2 14111815 28786513 28786513 29000000 155000000";
    let api = "api 10 e2 13037136 28000000 28000000 28000000 145000000";
    let expected = vec![
        want(30, &[db, web], 10, 3),
        want(
            30,
            &[
                "1 15 e3 14975571 28786513 28786513 29000000 225000000",
                "2 15 e2 15892196 29949488 29949488 30000000 240000000",
            ],
            0,
            2,
        ),
        want(
            5,
            &[
                "bob 4 e4 16864926 28000000 28000000 28000000 74000000",
                "Alice Smith 1 e1 1000000 1000000 1000000 1000000 1000000",
            ],
            0,
            2,
        ),
        want(
            3,
            &["job 3 e1 25060392 28000000 28000000 28000000 75000000"],
            0,
            1,
        ),
        want(
            6,
            &["queue.process 6 e1 10908892 26000000 26000000 26000000 81000000"],
            0,
            1,
        ),
        want(30, &[api, web, db], 0, 3),
        want(30, &[db], 20, 3),
        want(0, &[], 0, 0),
    ];
    assert_eq!(answers(&root), expected);
    state.turn_cold(day, &mut r).unwrap();
    assert!(!root.join(day.to_string()).exists());
    assert_eq!(answers(&root), expected);
    let q = query(None, By::Name, Sort::Count, 1);
    let cold = stats(&root, &q).unwrap().cold.unwrap();
    assert_eq!(
        (cold.corrupt_blocks, cold.store_failed, cold.unscanned_to_ns),
        (0, false, None)
    );
    let _fake = upload(&root, &mut state, &r);
    assert_eq!(answers(&root), expected);
    state.close_all().unwrap();
}

#[test]
fn a_group_that_comes_back_after_it_was_dropped_is_partial() {
    let mut t = Tally::new(2);
    let text = |s| Some(KeyRef::Text(s));
    for _ in 0..3 {
        t.add(text("a"), 10 * MS, false);
    }
    t.add(text("b"), 20 * MS, true);
    t.add(text("b"), 20 * MS, true);
    // A third group: the half with the fewest spans goes, b and c, so the
    // floor is b's 2.
    assert_eq!(t.add(text("c"), 30 * MS, false), None);
    assert_eq!(t.generation, 1);
    let slot = t.add(text("b"), 40 * MS, false);
    assert_eq!(slot, Some(1));
    t.add(None, 50 * MS, false);
    let q = query(None, By::Name, Sort::Count, 10);
    let s = answer(t, &q, None, None);
    assert_eq!(
        summary(&s),
        (
            8,
            vec![
                "a 3 e0 10000000 10000000 10000000 10000000 30000000".to_owned(),
                "b 1 e0 40000000 40000000 40000000 40000000 40000000 up to Some(3) partial true"
                    .to_owned(),
            ],
            3,
            1,
            None
        )
    );
    assert_eq!(s.capped, Some(2));
}

#[test]
fn a_tally_keeps_at_most_its_cap_and_a_reader_may_keep_its_slots_meanwhile() {
    let mut t = Tally::new(1_000);
    for i in 0..1_000u64 {
        assert_eq!(
            t.add(Some(KeyRef::Num(i)), MS, false),
            Some(usize::try_from(i).unwrap())
        );
    }
    t.add_at(7, 2 * MS, true);
    assert_eq!(t.generation, 0);
    t.add(Some(KeyRef::Num(5_000)), MS, false);
    assert_eq!(t.generation, 1);
    let (groups, distinct) = t.into_groups();
    // Group 7 had 2 spans, every other 1: the cut at the median keeps 7.
    let kept: Vec<String> = groups
        .iter()
        .map(|(k, e)| format!("{k:?} {}", e.seen))
        .collect();
    assert_eq!((kept, distinct), (vec!["Num(7) 2".to_owned()], None));
}

#[test]
fn stats_out_of_time_keep_what_they_read_and_say_where_they_stopped() {
    let (root, mut state, mut r, day) = fixture("span-stats-budget");
    state.turn_cold(day, &mut r).unwrap();
    let mut today = super::super::super::tests::span(99, now_ns() - 1_000_000_000);
    today.duration = MS;
    // The day of the span itself, so midnight passing in between does no
    // harm.
    let today_ends = super::super::bounds(day_of(today.end)).1;
    state.add(vec![today]).unwrap();
    state.commit().unwrap();
    let q = query(None, By::Name, Sort::Count, 10);
    let left = blocks_left(0);
    let s = stats(&root, &q).unwrap();
    drop(left);
    assert_eq!(
        summary(&s).1,
        ["job 1 e0 1000000 1000000 1000000 1000000 1000000"]
    );
    assert!(s.unscanned_to.is_some_and(|at| day_of(at) == day));
    assert_eq!(s.unscanned_to, s.cold.unwrap().unscanned_to_ns);
    // An attribute group reads stored documents, which the budget cuts:
    // today is left whole, and every day before.
    let by_user = query(None, By::Attribute("user".into()), Sort::Count, 10);
    let none = stats_for(&root, &by_user, Duration::ZERO).unwrap();
    assert_eq!(
        (none.total, none.unscanned_to, none.cold),
        (0, Some(today_ends), None)
    );
    state.close_all().unwrap();
}

#[test]
fn a_store_that_is_down_stops_the_stats_there() {
    let (root, mut state, mut r, day) = fixture("span-stats-down");
    state.turn_cold(day, &mut r).unwrap();
    let fake = upload(&root, &mut state, &r);
    fake.faults().down = true;
    let s = stats(&root, &query(None, By::Op, Sort::Count, 10)).unwrap();
    assert_eq!(s.total, 0);
    assert!(s.cold.unwrap().store_failed);
    assert!(s.unscanned_to.is_some_and(|at| day_of(at) == day));
    state.close_all().unwrap();
}

#[test]
fn a_wrong_top_or_group_fails_before_any_read() {
    let root = scratch("span-stats-invalid");
    let e = stats(&root, &query(None, By::Name, Sort::Count, 0)).unwrap_err();
    assert_eq!(format!("{e:#}"), "top is 1 to 100, not 0");
    let e = capped_at(
        &root,
        &query(Some("kind:worker"), By::Name, Sort::Count, 5),
        Duration::ZERO,
        10,
    );
    assert_eq!(
        format!("{:#}", e.unwrap_err()),
        r#"invalid query "kind:worker": kind is unspecified, internal, server, client, producer or consumer, not "worker""#
    );
    assert_eq!(
        By::parse("attributes.http.route"),
        Ok(By::Attribute("http.route".into()))
    );
    assert_eq!(
        By::parse("level"),
        Err(r#"cannot group by "level": by takes name, service, op, project or attributes.<path>, such as attributes.http.route"#.into())
    );
    assert_eq!(
        By::parse("attributes.a..b"),
        Err(r#"cannot group by "attributes.a..b": by takes name, service, op, project or attributes.<path>, such as attributes.http.route"#.into())
    );
}

#[test]
fn a_window_reads_only_its_days() {
    let (root, mut state, _r, day) = fixture("span-stats-window");
    let q = |since: i64, until: i64| StatsQuery {
        since,
        until,
        ..query(None, By::Name, Sort::Count, 10)
    };
    let (start, end) = super::super::bounds(day);
    let count = |q: StatsQuery| stats(&root, &q).unwrap().total;
    assert_eq!(count(q(start, end)), 30);
    // Span i ends at 01:00 plus i seconds and i * 7 ns.
    let hour = start + 3_600 * 1_000_000_000;
    assert_eq!(count(q(hour + 10 * 1_000_000_007, end)), 20);
    assert_eq!(count(q(start + DAY_NS, i64::MAX)), 0);
    assert_eq!(count(q(end, start)), 0);
    state.close_all().unwrap();
}
