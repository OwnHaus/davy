use super::*;
use crate::{
    event::{ErrorEvent, Timestamp},
    items::health,
    query, store, test_support,
};
use rusqlite::params;
use serde_json::json;
use std::{path::PathBuf, sync::atomic::AtomicUsize};

/// 2025-11-20, 21 and 22 at 00:00 UTC, the days of [`window`], in unix
/// milliseconds.
const DAY1: Timestamp = 1_763_596_800_000;
const DAY2: Timestamp = DAY1 + D;
const DAY3: Timestamp = DAY2 + D;
const H: Timestamp = 3_600_000;
const D: Timestamp = 86_400_000;
const CRASHED: i64 = 2 | 4;
const ERRORED: i64 = 2;

/// A budget never spent.
fn ample() -> bool {
    false
}

/// A budget spent from the start.
fn spent() -> bool {
    true
}

/// A budget spent from the `n`th look on, counting from 0, whether a look
/// comes between days or from the progress handler.
fn spent_after(n: usize) -> impl Fn() -> bool + Send + Sync + 'static {
    let looks = AtomicUsize::new(0);
    move || looks.fetch_add(1, Ordering::Relaxed) >= n
}

/// The 72 hours of 2025-11-20 to 2025-11-22.
fn window() -> Window {
    Window::parse(
        Some("2025-11-20T00:00:00Z"),
        Some("2025-11-23T00:00:00Z"),
        0,
    )
    .unwrap()
}

/// A data directory with the projects `shop`, 1, and `api`, 2, written
/// through its own connection and read through `query::open`.
struct Store {
    data: PathBuf,
    c: Connection,
    ids: u32,
}

impl Store {
    fn new() -> Self {
        let data = test_support::scratch("compare-sqlite");
        let c = store::open(&data).unwrap();
        for slug in ["shop", "api"] {
            store::create_project(&c, slug).unwrap();
        }
        Self { data, c, ids: 0 }
    }

    /// Ingests an event of `project` at `at` with `message` as its title.
    fn event(&mut self, project: i64, at: Timestamp, release: &str, level: &str, message: &str) {
        self.env_event(project, at, release, "production", level, message);
    }

    fn env_event(
        &mut self,
        project: i64,
        at: Timestamp,
        release: &str,
        environment: &str,
        level: &str,
        message: &str,
    ) {
        self.ids += 1;
        let raw = json!({
            "event_id": format!("{:032x}", self.ids),
            "message": message,
            "level": level,
            "release": release,
            "environment": environment,
        });
        let e = ErrorEvent {
            timestamp: at,
            received_at: at,
            ..ErrorEvent::parse(raw).unwrap()
        };
        store::insert(&self.c, project, &e).unwrap();
    }

    /// A row of `release_sessions`: started, errored, crashed, abnormal.
    fn sessions(
        &self,
        project: i64,
        hour: Timestamp,
        release: &str,
        environment: &str,
        n: [i64; 4],
    ) {
        self.c
            .execute(
                "INSERT INTO release_sessions VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![project, hour, release, environment, n[0], n[1], n[2], n[3]],
            )
            .unwrap();
    }

    /// Rows of `release_users` for each of `users` on `day`.
    fn users(
        &self,
        project: i64,
        day: Timestamp,
        release: &str,
        environment: &str,
        users: impl IntoIterator<Item = i64>,
        flags: i64,
    ) {
        for user in users {
            self.c
                .execute(
                    "INSERT INTO release_users VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![day, project, release, environment, user, flags],
                )
                .unwrap();
        }
    }

    /// What the cohorts count over [`window`], read through
    /// `query::open_snapshot` until `passed`.
    fn read(
        &self,
        column: Column,
        cohorts: &[(i64, &str)],
        passed: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Read {
        let mut r = reader(&self.data);
        read(&mut r, &targets(column, cohorts), &window(), passed).unwrap()
    }
}

/// A connection of `query::open_snapshot` with the schema read. SQLite
/// reads it on a connection's first statement, under the progress
/// handler, so a test that counts looks starts with it read.
fn reader(data: &std::path::Path) -> Connection {
    let c = query::open_snapshot(data).unwrap();
    let tables: i64 = c
        .query_row("SELECT count(*) FROM sqlite_schema", [], |r| r.get(0))
        .unwrap();
    assert!(tables > 0);
    c
}

fn targets(column: Column, cohorts: &[(i64, &str)]) -> Targets {
    Targets {
        column,
        cohorts: cohorts.iter().map(|&(p, v)| (p, v.to_owned())).collect(),
    }
}

/// Events, sessions and users of two releases, two environments and two
/// projects, each inside the window, and some just outside it.
fn seed(s: &mut Store) {
    s.event(1, DAY3 + H, "1.5.0", "error", "boom"); // issue 1
    s.event(1, DAY1 + 5 * H, "1.4.0", "fatal", "crash"); // issue 2
    s.event(2, DAY3 + H, "1.5.0", "error", "boom"); // issue 3, of api
    s.env_event(1, DAY3 + 2 * H, "1.5.0", "staging", "warning", "boom");
    s.event(1, DAY1 - 1, "1.4.0", "error", "boom");
    s.event(1, DAY3 + D, "1.5.0", "error", "boom");
    s.sessions(1, DAY3 + H, "1.5.0", "production", [10, 1, 0, 0]);
    s.sessions(1, DAY3 + H, "1.5.0", "staging", [4, 0, 0, 1]);
    s.sessions(1, DAY1 + 5 * H, "1.4.0", "production", [20, 2, 1, 0]);
    s.sessions(1, DAY1 - H, "1.4.0", "production", [99, 9, 9, 9]);
    s.sessions(1, DAY3 + D, "1.5.0", "production", [99, 9, 9, 9]);
    s.sessions(2, DAY3, "1.5.0", "production", [7, 0, 0, 0]);
    s.users(1, DAY3, "1.5.0", "production", 1..=3, 0);
    s.users(1, DAY3, "1.5.0", "staging", 3..=4, 0);
    s.users(1, DAY1, "1.4.0", "production", [1], CRASHED);
    s.users(1, DAY1 - D, "1.4.0", "production", [9], CRASHED);
    s.users(1, DAY3 + D, "1.5.0", "production", [9], CRASHED);
    s.users(2, DAY3, "1.5.0", "production", [1], 0);
}

/// A cohort's numbers but its top issues: events, errors, per hour, per
/// 1,000 sessions, issues; started, errored, crashed, abnormal; users,
/// errored users and crashed users.
type Summary = (u64, u64, f64, Option<f64>, u64, [u64; 4], Option<[u64; 3]>);

fn summary(c: &Counted) -> Summary {
    let (e, s) = (&c.errors, &c.sessions);
    (
        e.events,
        e.errors,
        e.per_hour,
        e.per_1k_sessions,
        e.issues,
        [s.started, s.errored, s.crashed, s.abnormal],
        c.users
            .as_ref()
            .map(|u| [u.users, u.errored_users, u.crashed_users]),
    )
}

/// Issue id, events and `only_here` of each top issue.
fn top(c: &Counted) -> Vec<(i64, &str, u64, Option<bool>)> {
    c.errors
        .top_issues
        .iter()
        .map(|i| (i.id, i.title.as_str(), i.events, i.only_here))
        .collect()
}

#[test]
fn crash_free_equals_release_health_over_the_same_rows() {
    let s = Store::new();
    s.sessions(1, DAY3 + 7 * H, "1.5.0", "production", [125, 30, 23, 2]);
    s.sessions(1, DAY3 + 7 * H, "1.4.0", "production", [10, 0, 0, 0]);
    s.users(1, DAY3, "1.5.0", "production", 0..23, CRASHED);
    s.users(1, DAY3, "1.5.0", "production", 23..33, ERRORED);
    s.users(1, DAY3, "1.5.0", "production", 33..125, 0);
    let read = s.read(Column::Release, &[(1, "1.5.0"), (1, "1.4.0")], ample);
    let new = &read.cohorts[0];
    assert_eq!(
        new.sessions,
        Sessions {
            started: 125,
            errored: 30,
            crashed: 23,
            abnormal: 2,
            crash_free: Some(81.6),
            errored_share: Some(24.0),
        }
    );
    assert_eq!(
        new.users,
        Some(Users {
            users: 125,
            errored_users: 33,
            crashed_users: 23,
            crash_free_users: 81.6,
        })
    );
    assert_eq!(read.cohorts[1].users, None);
    let health = health::releases(&s.c, Some(1), DAY1).unwrap();
    let r = health.iter().find(|r| r.release == "1.5.0").unwrap();
    assert_eq!(
        (r.crash_free_sessions, r.crash_free_users),
        (Some(81.6), Some(81.6))
    );
    assert_eq!(r.crash_free_sessions, new.sessions.crash_free);
    let users = new.users.as_ref().unwrap();
    assert_eq!(r.crash_free_users, Some(users.crash_free_users));
    assert_eq!(
        (r.sessions, r.crashed, r.users, r.crashed_users),
        (125, 23, 125, 23)
    );
}

#[test]
fn a_release_sums_its_rows_of_every_environment_inside_the_window() {
    let mut s = Store::new();
    seed(&mut s);
    let read = s.read(Column::Release, &[(1, "1.5.0"), (1, "1.4.0")], ample);
    assert_eq!(read.unscanned_to, PerSource::default());
    assert!(!read.users_cut);
    let [new, old] = &read.cohorts[..] else {
        panic!("{read:?}")
    };
    assert_eq!(
        summary(new),
        (2, 1, 0.03, Some(142.86), 1, [14, 1, 0, 1], Some([4, 0, 0]))
    );
    assert_eq!(
        summary(old),
        (1, 1, 0.01, Some(50.0), 1, [20, 2, 1, 0], Some([1, 1, 1]))
    );
    assert_eq!(top(new), vec![(1, "boom", 2, Some(true))]);
    assert_eq!(top(old), vec![(2, "crash", 1, Some(true))]);
    assert_eq!(
        new.seen,
        Some(Seen {
            from: "2025-11-22T01:00:00Z".to_owned(),
            to: "2025-11-22T02:00:00Z".to_owned(),
        })
    );
    assert_eq!(
        old.seen,
        Some(Seen {
            from: "2025-11-20T05:00:00Z".to_owned(),
            to: "2025-11-20T05:00:00Z".to_owned(),
        })
    );
}

#[test]
fn an_environment_sums_its_rows_and_shares_an_issue_with_the_other() {
    let mut s = Store::new();
    seed(&mut s);
    let read = s.read(
        Column::Environment,
        &[(1, "production"), (1, "staging")],
        ample,
    );
    let [prod, staging] = &read.cohorts[..] else {
        panic!("{read:?}")
    };
    assert_eq!(
        summary(prod),
        (2, 2, 0.03, Some(66.67), 2, [30, 3, 1, 0], Some([3, 1, 1]))
    );
    assert_eq!(
        summary(staging),
        (1, 0, 0.01, Some(250.0), 1, [4, 0, 0, 1], Some([2, 0, 0]))
    );
    // Issue 1 is in both, so it is only_here in neither; on a tie in
    // events the lower id comes first.
    assert_eq!(
        top(prod),
        vec![(1, "boom", 1, Some(false)), (2, "crash", 1, Some(true))]
    );
    assert_eq!(top(staging), vec![(1, "boom", 1, Some(false))]);
}

#[test]
fn a_project_sums_every_row_of_it_and_counts_a_user_once() {
    let mut s = Store::new();
    seed(&mut s);
    let read = s.read(Column::Project, &[(1, "shop"), (2, "api")], ample);
    let [shop, api] = &read.cohorts[..] else {
        panic!("{read:?}")
    };
    // User 1 came back on two days and user 3 in two environments.
    assert_eq!(
        summary(shop),
        (3, 2, 0.04, Some(88.24), 2, [34, 3, 1, 1], Some([4, 1, 1]))
    );
    assert_eq!(
        summary(api),
        (1, 1, 0.01, Some(142.86), 1, [7, 0, 0, 0], Some([1, 0, 0]))
    );
    // Two projects never share an issue, so only_here is left out.
    assert_eq!(top(shop), vec![(1, "boom", 2, None), (2, "crash", 1, None)]);
    assert_eq!(top(api), vec![(3, "boom", 1, None)]);
}

#[test]
fn a_value_that_matches_nothing_counts_zeros() {
    let mut s = Store::new();
    seed(&mut s);
    let read = s.read(Column::Release, &[(1, "1.5.0"), (1, "1.6.0")], ample);
    let none = &read.cohorts[1];
    assert_eq!(summary(none), (0, 0, 0.0, None, 0, [0; 4], None));
    assert_eq!((none.seen.as_ref(), top(none)), (None, vec![]));
}

#[test]
fn top_issues_are_five_by_events_then_id() {
    let mut s = Store::new();
    // Titles of words, as an issue is grouped by its message without
    // its numbers.
    let titles = ["ant", "bee", "cat", "dog", "eel", "fox"];
    for (title, events) in titles.into_iter().zip([1, 3, 2, 3, 1, 4]) {
        for i in 0..events {
            s.event(1, DAY2 + i, "1.5.0", "error", title);
        }
    }
    s.event(1, DAY2, "1.4.0", "error", "cat");
    let read = s.read(Column::Release, &[(1, "1.5.0"), (1, "1.4.0")], ample);
    assert_eq!(read.cohorts[0].errors.issues, 6);
    assert_eq!(
        top(&read.cohorts[0]),
        vec![
            (6, "fox", 4, Some(true)),
            (2, "bee", 3, Some(true)),
            (4, "dog", 3, Some(true)),
            (3, "cat", 2, Some(false)),
            (1, "ant", 1, Some(true)),
        ]
    );
}

#[test]
fn a_zero_budget_cuts_both_sources_at_until_and_leaves_the_users_out() {
    let mut s = Store::new();
    seed(&mut s);
    // Enough rows that the count runs past the progress handler's steps.
    s.users(1, DAY3, "1.5.0", "production", 100..1_100, 0);
    let read = s.read(Column::Release, &[(1, "1.5.0"), (1, "1.4.0")], spent);
    let until = Some("2025-11-23T00:00:00Z".to_owned());
    assert_eq!(
        read.unscanned_to,
        PerSource {
            errors: until.clone(),
            sessions: until,
            spans: None,
        }
    );
    assert!(read.users_cut);
    for c in &read.cohorts {
        assert_eq!(summary(c), (0, 0, 0.0, None, 0, [0; 4], None));
        assert_eq!(c.seen, None);
    }
}

#[test]
fn a_cut_between_days_keeps_the_newer_days_of_both_sources() {
    let mut s = Store::new();
    seed(&mut s);
    // The look before the newest day finds the budget left, the next one
    // spent.
    let read = s.read(
        Column::Release,
        &[(1, "1.5.0"), (1, "1.4.0")],
        spent_after(1),
    );
    let day2_end = Some("2025-11-22T00:00:00Z".to_owned());
    assert_eq!(read.unscanned_to.errors, day2_end);
    assert_eq!(read.unscanned_to.sessions, day2_end);
    assert_eq!(read.hours, 24);
    assert!(!read.users_cut);
    let [new, old] = &read.cohorts[..] else {
        panic!("{read:?}")
    };
    // 2 events over the 24 hours read, not the window's 72.
    assert_eq!(
        summary(new),
        (2, 1, 0.08, Some(142.86), 1, [14, 1, 0, 1], Some([4, 0, 0]))
    );
    // The users are counted whole; the older day's events and sessions
    // are not.
    assert_eq!(summary(old), (0, 0, 0.0, None, 0, [0; 4], Some([1, 1, 1])));
    assert_eq!(old.seen, None);
}

#[test]
fn a_cut_leaves_only_here_out_as_unread_days_may_share_the_issue() {
    let mut s = Store::new();
    seed(&mut s);
    // Issue 1 of the newer release also has an event of the older one in
    // the oldest day, which the cut leaves unread.
    s.event(1, DAY1 + 6 * H, "1.4.0", "error", "boom");
    let read = s.read(
        Column::Release,
        &[(1, "1.5.0"), (1, "1.4.0")],
        spent_after(2),
    );
    assert_eq!(
        read.unscanned_to.errors,
        Some("2025-11-21T00:00:00Z".to_owned())
    );
    assert_eq!(read.hours, 48);
    assert_eq!(top(&read.cohorts[0]), vec![(1, "boom", 2, None)]);
}

#[test]
fn a_day_whose_sessions_are_stopped_is_dropped_with_its_errors() {
    let mut s = Store::new();
    seed(&mut s);
    // The newest day's sessions run past the progress handler's steps;
    // its errors, a row, do not.
    for e in 0..1_100 {
        s.sessions(1, DAY3 + 3 * H, "1.5.0", &format!("e{e}"), [1, 0, 0, 0]);
    }
    let read = s.read(
        Column::Release,
        &[(1, "1.5.0"), (1, "1.4.0")],
        spent_after(1),
    );
    let until = Some("2025-11-23T00:00:00Z".to_owned());
    assert_eq!(
        (&read.unscanned_to.errors, &read.unscanned_to.sessions),
        (&until, &until)
    );
    assert_eq!(read.hours, 0);
    for c in &read.cohorts {
        assert_eq!(
            (c.errors.events, c.sessions.started, &c.seen),
            (0, 0, &None)
        );
    }
}

/// A big statement on `c`, which a progress handler left set and spent
/// would stop.
fn long_statement(c: &Connection) -> rusqlite::Result<i64> {
    c.query_row(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<100000)
         SELECT count(*) FROM n",
        [],
        |r| r.get(0),
    )
}

#[test]
fn the_progress_handler_and_the_transaction_end_with_the_read() {
    let mut s = Store::new();
    seed(&mut s);
    let t = targets(Column::Release, &[(1, "1.5.0"), (1, "1.4.0")]);
    for ok in [true, false] {
        if !ok {
            // A release that is no text fails the sessions read of its day.
            s.c.execute(
                "INSERT INTO release_sessions VALUES (1, ?1, X'FF', 'production', 1, 0, 0, 0)",
                [DAY2],
            )
            .unwrap();
        }
        let mut c = reader(&s.data);
        let late = Arc::new(AtomicBool::new(false));
        let passed = {
            let late = Arc::clone(&late);
            move || late.load(Ordering::Relaxed)
        };
        let got = read(&mut c, &t, &window(), passed);
        assert_eq!(got.is_ok(), ok, "{got:?}");
        late.store(true, Ordering::Relaxed);
        assert_eq!(long_statement(&c).unwrap(), 100_000);
        assert!(c.is_autocommit());
    }
}

#[test]
fn every_number_and_title_is_of_the_moment_the_read_began() {
    let mut s = Store::new();
    seed(&mut s);
    let writer = std::sync::Mutex::new(store::open(&s.data).unwrap());
    let looks = AtomicUsize::new(0);
    // After the newest day is read, a writer renames the older release's
    // issue and adds sessions to its day.
    let passed = move || {
        if looks.fetch_add(1, Ordering::Relaxed) == 1 {
            let w = writer.lock().unwrap();
            w.execute("UPDATE issues SET title='renamed' WHERE id=2", [])
                .unwrap();
            w.execute(
                "INSERT INTO release_sessions VALUES (1, ?1, '1.4.0', 'production', 50, 0, 0, 0)",
                [DAY1 + 6 * H],
            )
            .unwrap();
        }
        false
    };
    let read = s.read(Column::Release, &[(1, "1.5.0"), (1, "1.4.0")], passed);
    let old = &read.cohorts[1];
    assert_eq!(old.sessions.started, 20);
    assert_eq!(top(old), vec![(2, "crash", 1, Some(true))]);
    // The writer did write.
    assert_eq!(
        s.read(Column::Release, &[(1, "1.5.0"), (1, "1.4.0")], ample)
            .cohorts[1]
            .sessions
            .started,
        70
    );
}

#[test]
fn a_deadline_passes_at_its_budget() {
    assert!(deadline(Duration::ZERO)());
    assert!(!deadline(Duration::from_secs(3_600))());
    assert!(!deadline(Duration::MAX)());
}

#[test]
fn days_are_newest_first_and_cut_to_the_window() {
    let w = Window::parse(
        Some("2025-11-20T22:00:00Z"),
        Some("2025-11-22T01:00:00Z"),
        0,
    )
    .unwrap();
    let ms: Vec<(i64, i64)> = days(&w)
        .map(|(a, b)| (a / 1_000_000, b / 1_000_000))
        .collect();
    assert_eq!(
        ms,
        vec![(DAY3, DAY3 + H), (DAY2, DAY3), (DAY1 + 22 * H, DAY2)]
    );
}
