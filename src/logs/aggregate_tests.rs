//! A grouped count reads the same from hot and cold days, finds flat and
//! nested attributes, says what it did not read, and lists literal values.

use super::{CHECKS_LEFT, GroupBy, Grouped, Grouping, Key, group_for};
use crate::logs::{
    LogLevel, LogRecord, LogSource,
    store::{
        LogQuery, Overrides, State, cold::BLOCKS_LEFT, histogram_all, no_overrides, schema, variant,
    },
};
use crate::test_support::scratch;
use crate::time::{DAY_NS, day_of, midnight, now_ns};
use jiff::civil::Date;
use serde_json::{Value, json};
use std::{collections::HashMap, path::PathBuf, time::Duration};

/// Log `i` of a corpus of 60 at `ts`: projects 1 and 2 by turns, half of
/// them info, a quarter warn and a quarter error, the service missing on
/// every fifth, and the status code nested, flat or absent by thirds.
fn record(i: usize, ts: i64) -> LogRecord {
    let attributes = match i % 3 {
        0 => json!({"res": {"statusCode": 200}, "pid": i}),
        1 => json!({"res.statusCode": 500}),
        _ => json!({"res": {"statusCode": null}}),
    };
    let Value::Object(attributes) = attributes else {
        unreachable!()
    };
    LogRecord {
        project_id: if i.is_multiple_of(2) { 1 } else { 2 },
        timestamp: ts,
        observed_at: now_ns(),
        source: LogSource::Otlp,
        level: [
            LogLevel::Info,
            LogLevel::Info,
            LogLevel::Warn,
            LogLevel::Error,
        ][i % 4],
        level_unknown: false,
        message: if i.is_multiple_of(3) {
            "cache refreshed".into()
        } else {
            format!("request {i} completed")
        },
        service: (!i.is_multiple_of(5)).then(|| ["api", "worker"][i % 2].into()),
        trace_id: None,
        span_id: None,
        attributes,
    }
}

/// The day ten days ago, which the corpus is written to.
fn ten_days_ago() -> Date {
    day_of(now_ns() - 10 * DAY_NS)
}

/// A store under `target/` that a test leaves closed and removed, passed
/// or failed.
struct Store {
    dir: PathBuf,
    state: State,
}

impl Store {
    fn new(name: &str) -> Self {
        Self::with(name, no_overrides())
    }

    fn with(name: &str, overrides: Overrides) -> Self {
        let dir = scratch(name);
        let state = State::new(dir.clone(), 30, overrides);
        Self { dir, state }
    }

    /// Writes the corpus to `day`, a millisecond apart from its midnight,
    /// each log changed by `edit`.
    fn write(&mut self, day: Date, edit: impl Fn(&mut LogRecord)) -> &mut Self {
        let logs = (0..60).zip(0..).map(|(i, ms)| {
            let mut r = record(i, midnight(day) + ms * 1_000_000);
            edit(&mut r);
            r
        });
        self.state.add(logs.collect()).unwrap();
        self.state.commit().unwrap();
        self
    }

    /// Writes `day` to an index of the schema before patterns.
    fn before_patterns(&mut self, day: Date) -> &mut Self {
        let path = self.dir.join(day.to_string());
        std::fs::create_dir_all(&path).unwrap();
        tantivy::Index::create_in_dir(&path, variant(true, false).0).unwrap();
        self
    }

    fn cold(&mut self, day: Date) -> &mut Self {
        self.state.turn_cold(day).unwrap();
        self
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        drop(self.state.close_all());
        drop(std::fs::remove_dir_all(&self.dir));
    }
}

/// The corpus on the day ten days ago, hot or cold.
fn corpus(name: &str, cold: bool) -> (Store, Date) {
    let day = ten_days_ago();
    let mut s = Store::new(name);
    s.write(day, |_| {});
    if cold {
        s.cold(day);
    }
    (s, day)
}

fn everything() -> LogQuery {
    LogQuery {
        project: None,
        since: 0,
        until: now_ns() + DAY_NS,
        min_level: None,
        text: None,
        pattern: None,
        limit: 0,
        skip: 0,
    }
}

fn by(field: &str, top: usize) -> Grouping {
    Grouping {
        by: GroupBy::parse(field).unwrap(),
        top,
        per_bucket: false,
    }
}

/// Everything grouped by `field`, the top 10, with no budget.
fn all_by(s: &Store, field: &str) -> Grouped {
    group_for(&s.dir, &everything(), &by(field, 10), Duration::MAX).unwrap()
}

/// The values and counts listed, then other, missing and distinct.
type Listed = (Vec<(String, u64)>, u64, u64, Option<u64>);

fn listed(g: &Grouped) -> Listed {
    let name = |k: &Key| match k {
        Key::Num(n) => n.to_string(),
        Key::Text(t) => t.to_string(),
    };
    let groups = g
        .top
        .groups
        .iter()
        .map(|r| (name(&r.key), r.count))
        .collect();
    (groups, g.top.other, g.top.missing, g.top.distinct)
}

fn owned(groups: &[(&str, u64)]) -> Vec<(String, u64)> {
    groups.iter().map(|(v, n)| ((*v).to_owned(), *n)).collect()
}

#[test]
fn hot_and_cold_days_group_into_the_same_literal_counts() {
    let mut listed_by_tier = Vec::new();
    for cold in [false, true] {
        let (s, _) = corpus(&format!("aggregate-tiers-{cold}"), cold);
        let q = everything();
        let per_field = [
            "level",
            "project",
            "service",
            "pattern",
            "attributes.res.statusCode",
        ]
        .map(|f| all_by(&s, f));
        let counts = histogram_all(&s.dir, &q).unwrap().counts;
        for g in &per_field {
            assert_eq!(g.counts, counts, "{:?}: the buckets of count_logs", g.by);
            assert_eq!(g.unscanned_to, None);
            assert_eq!(g.cold.is_some(), cold);
        }
        let [level, project, service, pattern, status] = per_field.each_ref().map(listed);
        // Info 3, warn 4 and error 5: the tie goes to the lower code.
        assert_eq!(
            level,
            (owned(&[("3", 30), ("4", 15), ("5", 15)]), 0, 0, Some(3))
        );
        assert_eq!(project, (owned(&[("1", 30), ("2", 30)]), 0, 0, Some(2)));
        assert_eq!(
            service,
            (owned(&[("api", 24), ("worker", 24)]), 0, 12, Some(2))
        );
        assert_eq!(
            status,
            (owned(&[("200", 20), ("500", 20)]), 0, 20, Some(2)),
            "nested and flat keys alike, null as missing"
        );
        let pattern_counts: Vec<u64> = pattern.0.iter().map(|(_, n)| *n).collect();
        assert_eq!((pattern_counts, pattern.1, pattern.2), (vec![40, 20], 0, 0));
        listed_by_tier.push([level, project, service, pattern, status]);
    }
    assert_eq!(listed_by_tier[0], listed_by_tier[1], "hot and cold alike");
}

#[test]
fn filters_top_and_per_bucket_shape_the_groups_hot_and_cold() {
    for cold in [false, true] {
        let (s, day) = corpus(&format!("aggregate-filters-{cold}"), cold);
        let warn = LogQuery {
            min_level: Some(LogLevel::Warn),
            project: Some(1),
            ..everything()
        };
        // Project 1 holds the even logs; warn or worse are those of i % 4 == 2.
        let g = group_for(&s.dir, &warn, &by("service", 1), Duration::MAX).unwrap();
        assert_eq!(listed(&g), (owned(&[("api", 12)]), 0, 3, Some(1)));
        let text = LogQuery {
            text: Some("completed".into()),
            ..everything()
        };
        let g = group_for(&s.dir, &text, &by("level", 1), Duration::MAX).unwrap();
        assert_eq!(listed(&g), (owned(&[("3", 20)]), 20, 0, Some(3)));

        // Sixty buckets of a millisecond, one log each.
        let window = LogQuery {
            since: midnight(day),
            until: midnight(day) + 60 * 1_000_000 - 1,
            ..everything()
        };
        let g = Grouping {
            per_bucket: true,
            ..by("project", 10)
        };
        let g = group_for(&s.dir, &window, &g, Duration::MAX).unwrap();
        assert_eq!((g.from, g.step), (midnight(day), 1_000_000), "{cold}");
        assert_eq!(g.counts, [1; 60]);
        let alternate = |first: u64| -> Vec<u64> { (0..60).map(|i| (i + first) % 2).collect() };
        let groups: Vec<_> = g.top.groups.iter().map(|r| r.buckets.clone()).collect();
        assert_eq!(
            groups,
            [alternate(1), alternate(0)],
            "even logs are project 1's"
        );
        assert_eq!(g.cold.is_some(), cold);
    }
}

#[test]
fn a_day_from_before_patterns_counts_every_log_as_missing_a_pattern() {
    for cold in [false, true] {
        let day = ten_days_ago();
        let mut s = Store::new(&format!("aggregate-old-{cold}"));
        s.before_patterns(day).write(day, |_| {});
        if cold {
            s.cold(day);
        }
        assert_eq!(listed(&all_by(&s, "pattern")), (Vec::new(), 0, 60, Some(0)));
        assert_eq!(listed(&all_by(&s, "service")).2, 12);
    }
}

#[test]
fn a_spent_budget_cuts_only_attribute_and_cold_reads_and_says_where() {
    let (s, day) = corpus("aggregate-budget-hot", false);
    let q = everything();
    let g = group_for(&s.dir, &q, &by("level", 10), Duration::ZERO).unwrap();
    assert_eq!(
        (g.top.groups.len(), g.unscanned_to),
        (3, None),
        "fast fields finish"
    );
    let g = group_for(&s.dir, &q, &by("service", 10), Duration::ZERO).unwrap();
    assert_eq!(
        (g.top.missing, g.unscanned_to),
        (12, None),
        "postings finish"
    );
    let status = by("attributes.res.statusCode", 10);
    let g = group_for(&s.dir, &q, &status, Duration::ZERO).unwrap();
    let end_of_day = midnight(day) + DAY_NS - 1;
    assert_eq!(g.unscanned_to, Some(end_of_day));
    assert_eq!(listed(&g), (Vec::new(), 0, 0, Some(0)));
    assert_eq!(g.counts.iter().sum::<u64>(), 0, "only the logs it read");
    drop(s);

    let (s, day) = corpus("aggregate-budget-cold", true);
    // Project 2's block ends at log 59 and is read first; project 1's ends
    // at log 58 and is where the budget runs out.
    BLOCKS_LEFT.set(Some(1));
    let g = group_for(&s.dir, &q, &by("service", 10), Duration::MAX);
    BLOCKS_LEFT.set(None);
    let g = g.unwrap();
    assert_eq!(g.unscanned_to, Some(midnight(day) + 58 * 1_000_000));
    assert_eq!(listed(&g), (owned(&[("worker", 24)]), 0, 6, Some(1)));
    assert_eq!(g.counts.iter().sum::<u64>(), 30);
}

#[test]
fn the_deadline_cuts_a_hot_day_or_a_cold_block_in_the_middle() {
    let status = by("attributes.res.statusCode", 10);
    let (s, day) = corpus("aggregate-mid-hot", false);
    // The deadline passes at the 26th look, before log 25: logs 0 to 24
    // are read, 9 of status 200, 8 of 500 and 8 without one.
    CHECKS_LEFT.set(Some(25));
    let g = group_for(&s.dir, &everything(), &status, Duration::MAX);
    CHECKS_LEFT.set(None);
    let g = g.unwrap();
    assert_eq!(
        listed(&g),
        (owned(&[("200", 9), ("500", 8)]), 0, 8, Some(2))
    );
    assert_eq!(g.counts.iter().sum::<u64>(), 25);
    assert_eq!(g.unscanned_to, Some(midnight(day) + DAY_NS - 1));
    drop(s);

    let (s, day) = corpus("aggregate-mid-cold", true);
    // Project 2's block, the odd logs, is read first: logs 1 to 19 before
    // the deadline, 4 of status 500, 3 of 200 and 3 without one, and the
    // rest of that block and project 1's are not read.
    CHECKS_LEFT.set(Some(10));
    let g = group_for(&s.dir, &everything(), &status, Duration::MAX);
    CHECKS_LEFT.set(None);
    let g = g.unwrap();
    assert_eq!(
        listed(&g),
        (owned(&[("500", 4), ("200", 3)]), 0, 3, Some(2))
    );
    assert_eq!(g.counts.iter().sum::<u64>(), 10);
    assert_eq!(g.unscanned_to, Some(midnight(day) + 59 * 1_000_000));
    assert_eq!(g.cold.unwrap().unscanned_to_ns, g.unscanned_to);
}

#[test]
fn a_window_of_hot_and_cold_days_counts_both_in_one_call() {
    let (older, newer) = (ten_days_ago(), day_of(now_ns() - 9 * DAY_NS));
    let mut s = Store::new("aggregate-mixed");
    s.write(older, |_| {}).write(newer, |_| {}).cold(older);
    let g = all_by(&s, "service");
    assert_eq!(
        listed(&g),
        (owned(&[("api", 48), ("worker", 48)]), 0, 24, Some(2))
    );
    assert_eq!(
        g.counts,
        histogram_all(&s.dir, &everything()).unwrap().counts
    );
    assert_eq!(g.counts.iter().sum::<u64>(), 120);
    let cold = g.cold.unwrap();
    assert_eq!(
        (cold.from_ns, cold.to_ns),
        (midnight(older), midnight(newer) - 1),
        "the older day read cold, the newer hot"
    );
    let g = all_by(&s, "attributes.res.statusCode");
    assert_eq!(
        listed(&g),
        (owned(&[("200", 40), ("500", 40)]), 0, 40, Some(2))
    );
}

#[test]
fn deleted_logs_and_logs_past_retention_are_not_counted() {
    let day = ten_days_ago();
    let mut s = Store::new("aggregate-deleted");
    s.write(day, |_| {});
    s.state.close_all().unwrap();
    // Marked deleted and not merged away, as a pass that stopped leaves it.
    let index = tantivy::Index::open_in_dir(s.dir.join(day.to_string())).unwrap();
    let mut writer: tantivy::IndexWriter = index.writer_with_num_threads(1, 15_000_000).unwrap();
    writer.delete_term(tantivy::Term::from_field_u64(schema().1.project, 2));
    writer.commit().unwrap();
    drop(writer);
    let metas = index.searchable_segment_metas().unwrap();
    assert!(metas.iter().any(tantivy::index::SegmentMeta::has_deletes));
    for field in ["project", "service", "attributes.res.statusCode"] {
        assert_eq!(all_by(&s, field).counts.iter().sum::<u64>(), 30, "{field}");
    }
    assert_eq!(
        listed(&all_by(&s, "project")),
        (owned(&[("1", 30)]), 0, 0, Some(1))
    );
    drop(s);

    // Project 2 keeps 5 days, so its logs of ten days ago go.
    let overrides = Overrides::new(
        || Ok(HashMap::from([(2, 5)])),
        crate::retention::Lock::default(),
    );
    let mut s = Store::with("aggregate-retention", overrides);
    s.write(day, |_| {});
    s.state.retention(now_ns(), Duration::MAX).unwrap();
    for cold in [false, true] {
        if cold {
            s.cold(day);
        }
        let g = all_by(&s, "service");
        assert_eq!(listed(&g), (owned(&[("api", 24)]), 0, 6, Some(1)), "{cold}");
        assert_eq!(g.cold.is_some(), cold);
    }
}

#[test]
fn services_and_attribute_values_are_cut_at_200_characters_hot_and_cold() {
    let day = ten_days_ago();
    let long = |c: char| c.to_string().repeat(300);
    for cold in [false, true] {
        let mut s = Store::new(&format!("aggregate-long-{cold}"));
        s.write(day, |r| {
            // Two services and two values that differ past 200 characters.
            let (service, value) = if r.timestamp % 2_000_000 == 0 {
                (long('s'), long('v'))
            } else {
                (format!("{}t", long('s')), format!("{}w", long('v')))
            };
            r.service = Some(service);
            r.attributes.insert("long".into(), Value::String(value));
        });
        if cold {
            s.cold(day);
        }
        let cut = |c: char| c.to_string().repeat(200);
        let g = all_by(&s, "service");
        assert_eq!(listed(&g), (vec![(cut('s'), 60)], 0, 0, Some(1)), "{cold}");
        let g = all_by(&s, "attributes.long");
        assert_eq!(listed(&g), (vec![(cut('v'), 60)], 0, 0, Some(1)), "{cold}");
    }
}

#[test]
fn group_by_takes_the_fields_it_can_group_and_names_them_otherwise() {
    assert_eq!(GroupBy::parse("level"), Ok(GroupBy::Level));
    assert_eq!(
        GroupBy::parse("attributes.http.status_code"),
        Ok(GroupBy::Attribute("http.status_code".into()))
    );
    assert_eq!(
        GroupBy::parse("attributes.res.statusCode").map(|b| b.name()),
        Ok("attributes.res.statusCode".to_owned())
    );
    for bad in ["message", "trace_id", "attributes.", "attributes.a..b", ""] {
        let err = GroupBy::parse(bad).unwrap_err();
        assert!(
            err.contains("level, service, pattern, project or attributes.<path>"),
            "{err}"
        );
    }
    let dir = scratch("aggregate-top");
    let err = group_for(&dir, &everything(), &by("level", 0), Duration::MAX).unwrap_err();
    assert_eq!(err.to_string(), "top is 1 to 100, not 0");
    assert!(!dir.exists(), "nothing written");
}

#[test]
fn an_attribute_path_of_more_than_16_parts_or_256_bytes_is_refused() {
    let path = |parts: usize, len: usize| {
        let mut p = vec!["a"; parts].join(".");
        p.push_str(&"b".repeat(len - p.len()));
        format!("attributes.{p}")
    };
    assert!(GroupBy::parse(&path(16, 31)).is_ok());
    assert!(GroupBy::parse(&path(1, 256)).is_ok());
    assert_eq!(
        GroupBy::parse(&path(17, 33)),
        Err("cannot group by an attribute path of 17 parts and 33 bytes: a path has at most 16 parts and 256 bytes".into())
    );
    assert_eq!(
        GroupBy::parse(&path(1, 257)),
        Err("cannot group by an attribute path of 1 parts and 257 bytes: a path has at most 16 parts and 256 bytes".into())
    );
    assert!(
        GroupBy::parse(&path(4000, 7999)).is_err(),
        "the path that took 18 s"
    );
}

#[test]
fn attribute_values_read_as_text_from_the_longest_key_that_leads_somewhere() {
    let attrs = json!({
        "http": {"status_code": 404},
        "http.method": "GET",
        "ok": true,
        "tags": ["a", "b"],
        "user": {"id": 7, "name": "Zoë"},
        "a.b": {"x": 1},
        "a": {"b": {"c": 2}},
        "long": "x".repeat(300),
    });
    let at = |p: &str| super::attribute(&attrs, p).map(std::borrow::Cow::into_owned);
    assert_eq!(at("http.status_code").as_deref(), Some("404"));
    assert_eq!(at("http.method").as_deref(), Some("GET"));
    assert_eq!(at("ok").as_deref(), Some("true"));
    assert_eq!(at("tags").as_deref(), Some("[\"a\",\"b\"]"));
    assert_eq!(at("user").as_deref(), Some("{\"id\":7,\"name\":\"Zoë\"}"));
    assert_eq!(at("user.name").as_deref(), Some("Zoë"));
    assert_eq!(at("user.missing"), None);
    assert_eq!(at("a.b.x").as_deref(), Some("1"));
    assert_eq!(at("a.b.c"), None, "the key a.b wins and has no c");
    assert_eq!(at("long").map(|s| s.len()), Some(300), "the tally cuts");
}

#[test]
fn a_service_too_long_for_the_hot_index_counts_as_missing_hot_and_cold() {
    let day = ten_days_ago();
    let longest = tantivy::tokenizer::MAX_TOKEN_LEN;
    assert_eq!(longest, 65_530, "the bound design.md names");
    for cold in [false, true] {
        let mut s = Store::new(&format!("aggregate-huge-{cold}"));
        s.write(day, |r| {
            let len = longest + usize::from(r.timestamp % 2_000_000 != 0);
            r.service = Some("s".repeat(len));
        });
        if cold {
            s.cold(day);
        }
        let g = all_by(&s, "service");
        let cut = "s".repeat(200);
        assert_eq!(listed(&g), (vec![(cut, 30)], 0, 30, Some(1)), "{cold}");
        assert_eq!(g.counts.iter().sum::<u64>(), 60);
    }
}
