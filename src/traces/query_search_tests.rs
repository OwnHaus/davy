use super::{
    super::{
        Retention, State,
        cold::turn::tests::{nth, retention},
        tests::{MIDNIGHT, span},
    },
    Order, SpanQuery, Spans, bounds,
    cold::blocks_left,
    search, search_for,
};
use crate::{
    cold_store::fake::Fake,
    logs::store::cold::{
        Kind, layout,
        remote::{self, Remote},
        upload::Link,
    },
    test_support::scratch,
    time::{DAY_NS, day_of, now_ns},
    traces::{AttrValue, Span},
};
use std::{path::Path, sync::Arc, time::Duration};

const SECOND: i64 = 1_000_000_000;
const MS: u64 = 1_000_000;

/// Span `i` of `nth` with more to search: `i * 7 % 30 + 1` milliseconds
/// long, of service api, web or db by `i % 3`, and every fifth of user
/// "Alice Smith".
fn rich(day: jiff::civil::Date, i: u8) -> Span {
    let mut s = nth(day, i);
    s.duration = (u64::from(i) * 7 % 30 + 1) * MS;
    s.service = Some(["api", "web", "db"][usize::from(i % 3)].into());
    let user = if i.is_multiple_of(5) {
        "Alice Smith"
    } else {
        "bob"
    };
    s.attributes = vec![
        ("user".into(), AttrValue::Str(user.into())),
        ("at".into(), AttrValue::Str("2026-12-01T10:00:00Z".into())),
    ];
    s
}

pub(super) fn fixture(name: &str) -> (std::path::PathBuf, State, Retention, jiff::civil::Date) {
    let root = scratch(name);
    let day = day_of(now_ns() - 10 * DAY_NS);
    let mut state = State::new(root.clone());
    state.add((0..30).map(|i| rich(day, i)).collect()).unwrap();
    state.commit().unwrap();
    let r = retention(&root);
    (root, state, r, day)
}

fn query(text: Option<&str>, order: Order, limit: usize) -> SpanQuery {
    SpanQuery {
        project: None,
        since: 0,
        until: i64::MAX,
        text: text.map(str::to_owned),
        order,
        limit,
    }
}

/// The first byte of the span id of each span found.
fn ids(s: &Spans) -> Vec<u8> {
    s.spans.iter().map(|s| s.span_id[0]).collect()
}

/// What each query of the tier test finds under `root`.
fn answers(root: &Path) -> Vec<Vec<u8>> {
    let mut project_two = query(None, Order::Slowest, 3);
    project_two.project = Some(2);
    let qs = [
        query(None, Order::Newest, 5),
        query(Some("status:error"), Order::Newest, 10),
        query(Some("attributes.user:alice"), Order::Newest, 10),
        query(Some("service:web AND duration:>20ms"), Order::Newest, 10),
        project_two,
        query(Some("segment:true AND -status:error"), Order::Newest, 4),
        query(
            Some(r#"attributes.at:"2026-12-01T10:00:00Z""#),
            Order::Slowest,
            2,
        ),
        query(Some("status:error AND duration:<5ms"), Order::Slowest, 10),
        query(Some("queue.process AND duration:<5ms"), Order::Slowest, 10),
        query(Some("alice"), Order::Newest, 10),
    ];
    qs.iter().map(|q| ids(&search(root, q).unwrap())).collect()
}

/// Uploads the cold files of `root` to a fake store, leaving stubs.
pub(super) fn upload(root: &Path, state: &mut State, r: &Retention) -> Fake {
    let fake = Fake::start();
    let remote: Arc<Remote> = remote::fake_of(&fake, "davy", Kind::Spans);
    remote::register(root, Arc::clone(&remote));
    let (link, mut up) = Link::inline(root, remote.clone(), r.lock.clone()).unwrap();
    state.cold.remote = Some(remote);
    state.cold.upload = Some(link);
    up.pass().unwrap();
    state.settle_uploads(&r.lock).unwrap();
    fake
}

#[test]
fn a_search_finds_the_same_in_hot_cold_and_uploaded_days() {
    let (root, mut state, mut r, day) = fixture("span-search-tiers");
    let want: Vec<Vec<u8>> = vec![
        vec![30, 29, 28, 27, 26],
        vec![29, 22, 15, 8, 1],
        vec![26, 21, 16, 11, 6, 1],
        vec![26, 17, 5],
        vec![18, 22, 26],
        vec![28, 25, 19, 16],
        vec![18, 5],
        vec![1],
        vec![10, 27, 14, 1],
        // A bare word matches a whole name, service or op, and an
        // attribute only by its path.
        vec![],
    ];
    assert_eq!(answers(&root), want);
    state.turn_cold(day, &mut r).unwrap();
    assert!(!root.join(day.to_string()).exists());
    assert_eq!(answers(&root), want);
    let cold = search(&root, &query(None, Order::Newest, 5))
        .unwrap()
        .cold
        .unwrap();
    assert_eq!(
        (cold.corrupt_blocks, cold.store_failed, cold.unscanned_to_ns),
        (0, false, None)
    );
    let _fake = upload(&root, &mut state, &r);
    assert!(layout::segment_dir(&root, day, 1).join("1.dsr").exists());
    assert_eq!(answers(&root), want);
    state.close_all().unwrap();
}

#[test]
fn newest_first_reads_newer_days_first_and_slowest_first_every_day_of_the_window() {
    let root = scratch("span-search-days");
    let at = |n: i64, id: u8, ms: u64| {
        let mut s = span(id, MIDNIGHT + n * DAY_NS + 60 * SECOND);
        s.duration = ms * MS;
        s
    };
    let mut state = State::new(root.clone());
    state
        .add(vec![
            at(-2, 1, 900),
            at(-1, 2, 5),
            at(-1, 3, 7),
            at(0, 4, 1),
        ])
        .unwrap();
    state.commit().unwrap();
    assert_eq!(
        ids(&search(&root, &query(None, Order::Newest, 2)).unwrap()),
        [4, 3]
    );
    assert_eq!(
        ids(&search(&root, &query(None, Order::Slowest, 2)).unwrap()),
        [1, 3]
    );
    // The window takes day -1 only, and of it what ends from 60 s on.
    let mut q = query(None, Order::Slowest, 10);
    (q.since, q.until) = (MIDNIGHT - DAY_NS + 60 * SECOND, MIDNIGHT - 1);
    assert_eq!(ids(&search(&root, &q).unwrap()), [3, 2]);
    q.since += 1;
    assert_eq!(ids(&search(&root, &q).unwrap()), Vec::<u8>::new());
    assert_eq!(
        ids(&search(&root, &query(None, Order::Newest, 0)).unwrap()),
        Vec::<u8>::new()
    );
    state.close_all().unwrap();
}

#[test]
fn a_search_out_of_time_keeps_what_it_read_and_says_where_it_stopped() {
    let (root, mut state, mut r, day) = fixture("span-search-budget");
    state.turn_cold(day, &mut r).unwrap();
    let mut today = span(99, now_ns() - SECOND);
    today.duration = MS;
    state.add(vec![today]).unwrap();
    state.commit().unwrap();
    let left = blocks_left(0);
    let newest = search(&root, &query(None, Order::Newest, 10)).unwrap();
    drop(left);
    let left = blocks_left(0);
    let slowest = search(&root, &query(None, Order::Slowest, 10)).unwrap();
    drop(left);
    assert_eq!((ids(&newest), ids(&slowest)), (vec![99], vec![99]));
    assert!(newest.unscanned_to.is_some_and(|at| day_of(at) == day));
    assert_eq!(newest.unscanned_to, newest.cold.unwrap().unscanned_to_ns);
    assert_eq!(slowest.unscanned_to, Some(bounds(day).1));
    // Out of time before the first cold block, with the store fine.
    let q = query(None, Order::Slowest, 10);
    let none = search_for(&root, &q, Duration::ZERO).unwrap();
    assert_eq!(
        (ids(&none), none.unscanned_to),
        (vec![99], Some(bounds(day).1))
    );
    state.close_all().unwrap();
}

#[test]
fn a_store_that_is_down_stops_the_search_there() {
    let (root, mut state, mut r, day) = fixture("span-search-down");
    state.turn_cold(day, &mut r).unwrap();
    let fake = upload(&root, &mut state, &r);
    fake.faults().down = true;
    let s = search(
        &root,
        &query(Some("attributes.user:alice"), Order::Newest, 10),
    )
    .unwrap();
    assert_eq!(ids(&s), Vec::<u8>::new());
    assert!(s.cold.unwrap().store_failed);
    assert!(s.unscanned_to.is_some_and(|at| day_of(at) == day));
    state.close_all().unwrap();
}

#[test]
fn an_invalid_query_fails_before_any_read() {
    let root = scratch("span-search-invalid");
    let e = search(&root, &query(Some("kind:worker"), Order::Newest, 10)).unwrap_err();
    assert_eq!(
        format!("{e:#}"),
        r#"invalid query "kind:worker": kind is unspecified, internal, server, client, producer or consumer, not "worker""#
    );
}
