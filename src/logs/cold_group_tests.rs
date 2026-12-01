//! A cold grouped count takes a block whose rows share one value from its
//! header, and says so when the object store stopped the read.

use crate::logs::{
    LogLevel, LogRecord, LogSource,
    store::{
        LogQuery, State,
        aggregate::{GroupBy, Grouped, Grouping, Key, group_for},
        no_overrides,
    },
};
use crate::test_support::scratch;
use crate::time::{DAY_NS, day_of, midnight, now_ns};
use serde_json::Map;
use std::{path::PathBuf, time::Duration};

/// A store under `target/` that a test leaves closed and removed.
struct Store {
    dir: PathBuf,
    state: State,
}

impl Drop for Store {
    fn drop(&mut self) {
        drop(self.state.close_all());
        drop(std::fs::remove_dir_all(&self.dir));
    }
}

/// Forty logs of ten days ago, a millisecond apart, by turns of projects 1
/// and 2, each at the level `level(i)` gives, then turned cold if `cold`.
fn store(name: &str, level: impl Fn(usize) -> LogLevel, cold: bool) -> Store {
    let dir = scratch(name);
    let mut state = State::new(dir.clone(), 30, no_overrides());
    let day = day_of(now_ns() - 10 * DAY_NS);
    let logs = (0..40).zip(0..).map(|(i, ms)| LogRecord {
        project_id: if i % 2 == 0 { 1 } else { 2 },
        timestamp: midnight(day) + ms * 1_000_000,
        observed_at: now_ns(),
        source: LogSource::Otlp,
        level: level(i),
        level_unknown: false,
        message: format!("request {i} completed"),
        service: Some("api".into()),
        trace_id: None,
        span_id: None,
        attributes: Map::new(),
    });
    state.add(logs.collect()).unwrap();
    state.commit().unwrap();
    if cold {
        state.turn_cold(day).unwrap();
    }
    Store { dir, state }
}

fn grouped(s: &Store, field: &str) -> Grouped {
    let q = LogQuery {
        project: None,
        since: 0,
        until: now_ns() + DAY_NS,
        min_level: None,
        text: None,
        pattern: None,
        limit: 0,
        skip: 0,
    };
    let g = Grouping {
        by: GroupBy::parse(field).unwrap(),
        top: 10,
        per_bucket: false,
    };
    group_for(&s.dir, &q, &g, Duration::MAX).unwrap()
}

fn listed(g: &Grouped) -> Vec<(u64, u64)> {
    let num = |k: &Key| match k {
        Key::Num(n) => *n,
        Key::Text(_) => unreachable!("a level or project"),
    };
    g.top
        .groups
        .iter()
        .map(|r| (num(&r.key), r.count))
        .collect()
}

#[test]
fn a_block_of_one_level_counts_from_its_header_and_a_mixed_one_from_its_rows() {
    let one = |_| LogLevel::Warn;
    // Every fourth log is an error, all of them project 2's: project 1's
    // block is still all info and counts from its header.
    let mixed = |i: usize| [LogLevel::Info, LogLevel::Error][i % 4 / 3];
    for (name, level, rows, want) in [
        (
            "cold-group-one",
            &one as &dyn Fn(usize) -> LogLevel,
            0,
            vec![(4, 40)],
        ),
        ("cold-group-mixed", &mixed, 20, vec![(3, 30), (5, 10)]),
    ] {
        let (hot, cold) = (
            store(&format!("{name}-hot"), level, false),
            store(name, level, true),
        );
        let (h, c) = (grouped(&hot, "level"), grouped(&cold, "level"));
        assert_eq!((listed(&h), listed(&c)), (want.clone(), want), "{name}");
        assert_eq!(h.counts, c.counts);
        assert_eq!(c.cold.unwrap().rows, rows, "{name}: rows read");
        let p = grouped(&cold, "project");
        assert_eq!(listed(&p), [(1, 20), (2, 20)]);
        assert_eq!(p.cold.unwrap().rows, 0, "{name}: one project a block");
    }
}

#[test]
fn a_store_that_is_down_says_so_and_where_the_read_stopped() {
    let mut s = store("cold-group-down", |_| LogLevel::Info, true);
    let fake = crate::cold_store::fake::Fake::start();
    let r = super::super::remote::fake(&fake);
    super::super::remote::register(&s.dir, std::sync::Arc::clone(&r));
    s.state.cold.remote = Some(std::sync::Arc::clone(&r));
    let lock = s.state.overrides.lock.clone();
    let (link, mut up) = super::super::upload::Link::inline(&s.dir, r, lock).unwrap();
    s.state.cold.upload = Some(link);
    up.pass().unwrap();
    s.state.settle_uploads().unwrap();
    assert_eq!(listed(&grouped(&s, "attributes.user")), []);
    assert_eq!(
        grouped(&s, "service").top.groups[0].count,
        40,
        "the store up"
    );
    fake.faults().down = true;
    let g = grouped(&s, "service");
    fake.faults().down = false;
    let cold = g.cold.unwrap();
    assert!(cold.store_failed);
    let day = day_of(now_ns() - 10 * DAY_NS);
    assert_eq!(g.unscanned_to, Some(midnight(day) + 39 * 1_000_000));
    assert_eq!(cold.unscanned_to_ns, g.unscanned_to);
    assert_eq!(g.counts.iter().sum::<u64>(), 0);
}
