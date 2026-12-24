use super::{
    super::{
        super::{State, cold::turn::tests::nth, tests::span},
        bounds,
        cold::blocks_left,
        deadline::checks_left,
        search_tests::{fixture, upload},
        stats_tally::{KeyRef, Tally},
    },
    By, Group, Kept, Sort, Stats, StatsQuery, answer, capped_at, stats, stats_for,
};
use crate::{
    logs::store::aggregate::Key,
    test_support::scratch,
    time::{DAY_NS, day_of, now_ns},
    traces::Span,
};
use jiff::civil::Date;
use std::{path::Path, time::Duration};

const MS: u64 = 1_000_000;

fn query(text: Option<&str>, by: By, sort: Sort, top: usize) -> StatsQuery {
    StatsQuery {
        project: None,
        since: 0,
        until: i64::MAX,
        text: text.map(str::to_owned).into_iter().collect(),
        by,
        sort,
        top,
        values: Vec::new(),
        kept: Kept::default(),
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
        t.add(text("a"), 10 * MS, false, None);
    }
    t.add(text("b"), 20 * MS, true, None);
    t.add(text("b"), 20 * MS, true, None);
    // A third group: the half with the fewest spans goes, b and c, so the
    // floor is b's 2.
    assert_eq!(t.add(text("c"), 30 * MS, false, None), None);
    assert_eq!(t.generation, 1);
    let slot = t.add(text("b"), 40 * MS, false, None);
    assert_eq!(slot, Some(1));
    t.add(None, 50 * MS, false, None);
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
            t.add(Some(KeyRef::Num(i)), MS, false, None),
            Some(usize::try_from(i).unwrap())
        );
    }
    t.add_at(7, 2 * MS, true, None);
    assert_eq!(t.generation, 0);
    t.add(Some(KeyRef::Num(5_000)), MS, false, None);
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
    let mut today = span(99, now_ns() - 1_000_000_000);
    today.duration = MS;
    // The day of the span itself, so midnight passing in between does no
    // harm.
    let today_ends = bounds(day_of(today.end)).1;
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
    // The spelling of the span query, escaped, names the same key.
    assert_eq!(
        By::parse(r"attributes.http\.route"),
        Ok(By::Attribute("http.route".into()))
    );
    assert_eq!(
        By::parse("level"),
        Err(r#"cannot group by "level": by takes name, service, op, project, release, environment or attributes.<path>, such as attributes.http.route"#.into())
    );
    assert_eq!(
        By::parse("attributes.a..b"),
        Err(r#"cannot group by "attributes.a..b": by takes name, service, op, project, release, environment or attributes.<path>, such as attributes.http.route"#.into())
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
    let (start, end) = bounds(day);
    let count = |q: StatsQuery| stats(&root, &q).unwrap().total;
    assert_eq!(count(q(start, end)), 30);
    // Span i ends at 01:00 plus i seconds and i * 7 ns.
    let hour = start + 3_600 * 1_000_000_000;
    assert_eq!(count(q(hour + 10 * 1_000_000_007, end)), 20);
    assert_eq!(count(q(start + DAY_NS, i64::MAX)), 0);
    assert_eq!(count(q(end, start)), 0);
    state.close_all().unwrap();
}

/// `n` spans of project 1 on `day`, span `i` named `name(i)`, ending a
/// millisecond apart from 01:00 and lasting `i + 1` ms.
fn named(day: Date, n: u16, name: impl Fn(u16) -> String) -> Vec<Span> {
    (0..n)
        .map(|i| {
            let end = bounds(day).0 + 3_600 * 1_000_000_000 + i64::from(i) * 1_000_000;
            let mut s = span(1, end);
            s.span_id = (u64::from(i) + 1).to_be_bytes();
            s.name = name(i);
            s.duration = (u64::from(i) + 1) * MS;
            s
        })
        .collect()
}

#[test]
fn a_hot_read_out_of_time_stops_after_a_batch_and_cuts_at_its_day() {
    let root = scratch("span-stats-hot-cut");
    let day = day_of(now_ns() - 10 * DAY_NS);
    let mut state = State::new(root.clone());
    state
        .add(named(day, 100, |i| format!("n{}", i % 3)))
        .unwrap();
    state.commit().unwrap();
    for by in [By::Name, By::Project, By::Attribute("user".into())] {
        let q = query(None, by, Sort::Count, 10);
        // One look finds the deadline ahead and reads a batch of 64; the
        // next finds it passed.
        let left = checks_left(1);
        let s = stats(&root, &q).unwrap();
        drop(left);
        assert_eq!(
            (s.total, s.unscanned_to),
            (64, Some(bounds(day).1)),
            "{q:?}"
        );
        let whole = stats(&root, &q).unwrap();
        assert_eq!((whole.total, whole.unscanned_to), (100, None), "{q:?}");
    }
    state.close_all().unwrap();
}

#[test]
fn names_past_a_small_cap_on_two_hot_segments_count_within_their_bounds() {
    let root = scratch("span-stats-hot-cap");
    let day = day_of(now_ns() - 10 * DAY_NS);
    // Every other span is `heavy`, the rest have a name of their own.
    let name = |i: u16| match i % 2 {
        0 => "heavy".to_owned(),
        _ => format!("n{i}"),
    };
    let spans = named(day, 400, name);
    let mut state = State::new(root.clone());
    for half in spans.chunks(200) {
        state.add(half.to_vec()).unwrap();
        state.commit().unwrap();
    }
    let q = query(None, By::Name, Sort::Count, 100);
    let s = capped_at(&root, &q, Duration::from_secs(3_600), 8).unwrap();
    assert_eq!((s.total, s.capped, s.distinct), (400, Some(8), None));
    let heavy = &s.groups[0];
    let got = (&heavy.key, heavy.count, heavy.up_to, heavy.partial);
    assert_eq!(got, (&Key::Text("heavy".into()), 200, None, false));
    for g in &s.groups {
        let truth = spans.iter().filter(|x| *x.name == *key(g)).count();
        let truth = u64::try_from(truth).unwrap();
        assert!(
            g.count <= truth && truth <= g.up_to.unwrap_or(g.count),
            "{g:?}"
        );
    }
    let listed: u64 = s.groups.iter().map(|g| g.count).sum();
    assert_eq!(listed + s.other + s.missing, 400);
    state.close_all().unwrap();
}

fn key(g: &Group) -> &str {
    match &g.key {
        Key::Text(t) => t,
        Key::Num(_) => "",
    }
}

#[test]
fn a_day_hot_and_cold_at_once_counts_both() {
    let (root, mut state, mut r, day) = fixture("span-stats-hot-and-cold");
    let by_project = || summary(&stats(&root, &query(None, By::Project, Sort::Count, 10)).unwrap());
    let hot = by_project();
    state.turn_cold(day, &mut r).unwrap();
    assert_eq!(by_project(), hot);
    // A late span of project 1 makes the day hot and cold both.
    state.add(vec![nth(day, 30)]).unwrap();
    state.commit().unwrap();
    let (total, groups, ..) = by_project();
    assert_eq!(total, 31);
    assert!(groups[0].starts_with("1 16 "), "{groups:?}");
    state.close_all().unwrap();
}
