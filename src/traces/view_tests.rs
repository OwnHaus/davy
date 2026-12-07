//! The answers of the trace tools, on the fixture of two projects.

use super::{
    Filter, Order, Reader, Sort,
    fixture::{self, CHECKOUT, LONE, PLACE, REMOTE, ROOT, SELECT, STOCK},
    hex, limit, top,
};
use crate::{
    retention::Days,
    time::{self, DAY_NS},
};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

/// An hour, so a loaded machine cuts no read short.
const HOUR: Duration = Duration::from_secs(3_600);
const HOUR_NS: i64 = 3_600_000_000_000;

/// The fixture's root end: an hour back, so the log writer's retention,
/// which runs on the wall clock, keeps the line.
fn end() -> i64 {
    time::now_ns() - HOUR_NS
}

fn reader(data: &Path, days: u32, now: i64) -> Reader {
    Reader::open(data, Days::new(days).unwrap(), now)
        .unwrap()
        .with_budget(HOUR)
}

fn ids(spans: &[super::Shown]) -> Vec<String> {
    spans.iter().map(|s| s.id.clone()).collect()
}

#[test]
fn a_trace_is_a_tree_with_its_error_and_its_log() {
    let end = end();
    let data = fixture::data("view-trace", end);
    let r = reader(&data, 30, end + HOUR_NS);
    // No at: the day comes from the error event.
    let t = r.trace(&hex(&CHECKOUT), None, None).unwrap();
    assert_eq!(t.total, 4);
    assert_eq!(
        ids(&t.spans),
        [ROOT, REMOTE, PLACE, SELECT].map(|s| hex(&s))
    );
    let shape: Vec<_> = t
        .spans
        .iter()
        .map(|s| (s.depth, s.start_ms, s.project.as_deref()))
        .collect();
    assert_eq!(
        shape,
        [
            (Some(0), Some(0.0), Some("api")),
            (Some(1), Some(110.0), Some("web")),
            (Some(1), Some(140.0), Some("api")),
            (Some(2), Some(190.0), Some("api")),
        ]
    );
    // Attributes only on segments and failed spans.
    assert!(t.spans[0].attributes.is_some() && t.spans[3].attributes.is_some());
    assert!(t.spans[2].attributes.is_none());
    assert_eq!(t.errors.len(), 1);
    assert_eq!(t.errors[0].span.as_deref(), Some(hex(&SELECT).as_str()));
    assert_eq!(t.logs.len(), 1);
    assert_eq!(t.logs[0].message, "lock wait on orders");
    assert_eq!(t.truncated, None);
    let v = serde_json::to_value(&t).unwrap();
    assert_eq!(v["spans"][2]["segment"], Value::Null, "no false fields");
    assert_eq!(v["left_out"], Value::Null);
    assert_eq!(v["unscanned_to"], Value::Null);
}

#[test]
fn a_trace_of_one_project_names_no_project_and_another_is_never_read() {
    let end = end();
    let data = fixture::data("view-trace-project", end);
    let r = reader(&data, 30, end + HOUR_NS);
    let t = r.trace(&hex(&CHECKOUT), None, Some("api")).unwrap();
    assert_eq!(ids(&t.spans), [ROOT, PLACE, SELECT].map(|s| hex(&s)));
    assert!(t.spans.iter().all(|s| s.project.is_none()));
    // A trace of web alone, asked of api: nothing, not even its day.
    let at = time::rfc3339(end);
    let t = r.trace(&hex(&STOCK), Some(&at), Some("api")).unwrap();
    assert_eq!((t.total, t.spans.len()), (0, 0));
    let t = r.trace(&hex(&STOCK), Some(&at), None).unwrap();
    assert_eq!(ids(&t.spans), [hex(&LONE)]);
}

#[test]
fn a_span_by_id_has_every_attribute() {
    let end = end();
    let data = fixture::data("view-span", end);
    let r = reader(&data, 30, end + HOUR_NS);
    let s = r.span(&hex(&CHECKOUT), &hex(&PLACE), None, None).unwrap();
    assert_eq!(s.span.name, "OrderService.place");
    assert_eq!(s.span.project.as_deref(), Some("api"));
    let err = r
        .span(&hex(&CHECKOUT), &hex(&LONE), None, None)
        .unwrap_err();
    assert!(err.to_string().starts_with("no span 0505"), "{err}");
    assert!(r.span(&hex(&CHECKOUT), "zz", None, None).is_err());
    assert!(r.trace("not-a-trace", None, None).is_err());
}

#[test]
fn a_search_answers_the_filters_and_the_order() {
    let end = end();
    let data = fixture::data("view-search", end);
    let r = reader(&data, 30, end + HOUR_NS);
    let since = time::rfc3339(end - HOUR_NS);
    let window = (Some(since.as_str()), None);
    let failed = Filter {
        status: Some("error"),
        ..Filter::default()
    };
    let found = r
        .search(None, window, &failed, (Order::Slowest, 10))
        .unwrap();
    assert_eq!(ids(&found.spans), [ROOT, SELECT].map(|s| hex(&s)));
    let s = &found.spans[0];
    assert_eq!(s.trace_id.as_deref(), Some(hex(&CHECKOUT).as_str()));
    assert_eq!(s.end.as_deref(), Some(time::rfc3339(end).as_str()));
    assert_eq!(s.project.as_deref(), Some("api"));
    let web = r.search(Some("web"), window, &Filter::default(), (Order::Newest, 10));
    assert_eq!(ids(&web.unwrap().spans), [REMOTE, LONE].map(|s| hex(&s)));
    let slow = Filter {
        min_duration_ms: Some(1_550.0),
        service: Some("api"),
        ..Filter::default()
    };
    let found = r.search(None, window, &slow, (Order::Newest, 10)).unwrap();
    assert_eq!(ids(&found.spans), [ROOT, PLACE].map(|s| hex(&s)));
    let one = r.search(None, window, &Filter::default(), (Order::Newest, 1));
    assert_eq!(one.unwrap().spans.len(), 1);
}

#[test]
fn stats_group_by_name_and_name_projects_by_slug() {
    let end = end();
    let data = fixture::data("view-stats", end);
    let r = reader(&data, 30, end + HOUR_NS);
    let since = time::rfc3339(end - HOUR_NS);
    let window = (Some(since.as_str()), None);
    let segments = Filter {
        segment: Some(true),
        ..Filter::default()
    };
    let s = r
        .stats(None, window, &segments, ("name", Sort::Count, 10))
        .unwrap();
    let v = serde_json::to_value(&s).unwrap();
    assert_eq!(v["total"], 3);
    assert_eq!(v["groups"][0]["value"], "GET /stock");
    assert_eq!(v["groups"][0]["count"], 2);
    assert_eq!(v["groups"][1]["value"], "POST /checkout");
    assert_eq!(v["groups"][1]["error_rate"], 1.0);
    assert_eq!(
        v["groups"][1]["max_ms"].as_f64().map(f64::round),
        Some(1_840.0)
    );
    // The fixture's SDK gave no sample rate and Davy kept every trace.
    assert_eq!(v["sample_rate"], json!({"low": 1.0, "high": 1.0}));
    assert_eq!(v["note"], super::search::NOTE_RATED);
    let by = r.stats(
        None,
        window,
        &Filter::default(),
        ("project", Sort::Count, 10),
    );
    let values: Vec<_> = by
        .unwrap()
        .groups
        .into_iter()
        .map(|g| (g.value, g.count))
        .collect();
    assert_eq!(values, [("api".to_owned(), 3), ("web".to_owned(), 2)]);
    assert!(
        r.stats(None, window, &segments, ("dur", Sort::Count, 10))
            .is_err()
    );
}

#[test]
fn nothing_past_retention_and_no_removed_project_is_answered() {
    let end = end();
    let data = fixture::data("view-kept", end);
    let all = Filter::default();
    let search = |r: &Reader, project| {
        let found = r.search(project, (Some("365d"), None), &all, (Order::Newest, 10));
        found.map(|f| ids(&f.spans))
    };
    // Ten days on, a retention of 5 days keeps none of it, asked since a
    // year back or for the trace by its day.
    let later = reader(&data, 5, end + 10 * DAY_NS);
    assert_eq!(search(&later, None).unwrap(), Vec::<String>::new());
    let at = time::rfc3339(end);
    assert_eq!(
        later.trace(&hex(&CHECKOUT), Some(&at), None).unwrap().total,
        0
    );
    let stats = later.stats(None, (Some("365d"), None), &all, ("name", Sort::Count, 10));
    assert_eq!(stats.unwrap().total, 0);
    assert_eq!(
        search(&reader(&data, 30, end + 10 * DAY_NS), None)
            .unwrap()
            .len(),
        5
    );
    // web being removed: refused by name, left out of every answer.
    fixture::remove(&data, 2, "web");
    let r = reader(&data, 30, end + HOUR_NS);
    let err = search(&r, Some("web")).unwrap_err();
    assert!(err.to_string().contains("is being removed"), "{err}");
    assert_eq!(
        search(&r, None).unwrap(),
        [ROOT, PLACE, SELECT].map(|s| hex(&s))
    );
    let t = r.trace(&hex(&CHECKOUT), None, None).unwrap();
    assert_eq!(ids(&t.spans), [ROOT, PLACE, SELECT].map(|s| hex(&s)));
    assert!(r.trace(&hex(&CHECKOUT), None, Some("nope")).is_err());
}

#[test]
fn the_filters_are_capped_quoted_and_free_of_raw_fields() {
    let long = "a".repeat(1_001);
    let text = |f: Filter<'_>| f.text().map_err(|e| e.to_string());
    let err = text(Filter {
        query: Some(&long),
        ..Filter::default()
    });
    assert_eq!(err, Err("the query has at most 1000 characters".to_owned()));
    let err = text(Filter {
        service: Some(&long),
        ..Filter::default()
    });
    assert_eq!(err, Err("service has at most 1000 characters".to_owned()));
    let quoted = text(Filter {
        query: Some("status:error"),
        name: Some("a\" OR project:2"),
        min_duration_ms: Some(2.5),
        segment: Some(false),
        ..Filter::default()
    });
    assert_eq!(
        quoted,
        Ok(vec![
            "status:error".to_owned(),
            r#"name:"a\" OR project:2""#.to_owned(),
            "duration:>=2.5ms".to_owned(),
            "segment:false".to_owned(),
        ])
    );
    for raw in ["dur:>5", "trace_id:abc", "project:2"] {
        let err = text(Filter {
            query: Some(raw),
            ..Filter::default()
        });
        assert!(err.is_err(), "{raw}");
    }
    let min = |ms| {
        text(Filter {
            min_duration_ms: Some(ms),
            ..Filter::default()
        })
    };
    let refused = |shown: &str| {
        Err(format!(
            "min_duration_ms is a number of milliseconds from 0 to 31536000000 (a year), not {shown}"
        ))
    };
    assert_eq!(min(-1.0), refused("-1"));
    assert_eq!(min(1e300), refused("1e300"));
    assert_eq!(min(f64::NAN), refused("NaN"));
    assert_eq!(min(-0.0), Ok(vec!["duration:>=0ms".to_owned()]));
    assert_eq!(text(Filter::default()), Ok(vec![]));
    let blank = text(Filter {
        query: Some("  "),
        ..Filter::default()
    });
    assert_eq!(blank, Ok(vec![]));
    assert_eq!(
        (limit(None), limit(Some(0)), limit(Some(9_999))),
        (50, 1, 500)
    );
    assert_eq!((top(None), top(Some(0)), top(Some(9_999))), (20, 1, 100));
}

#[test]
fn a_query_cannot_close_the_group_it_is_put_in() {
    let text = |f: Filter<'_>| f.text().map_err(|e| format!("{e:#}"));
    let err = text(Filter {
        query: Some(r#"a) OR (name:"GET /stock""#),
        service: Some("api"),
        ..Filter::default()
    });
    assert_eq!(
        err,
        Err(r#"invalid query "a) OR (name:\"GET /stock\"": a syntax error"#.to_owned())
    );
}

#[test]
fn a_query_nested_past_the_limit_is_refused_as_the_log_search_refuses_it() {
    use crate::test_support::{nested, on_serve_stack};
    on_serve_stack(|| {
        let text = |q: &str| {
            Filter {
                query: Some(q),
                service: Some("a (b)"),
                segment: Some(true),
                ..Filter::default()
            }
            .text()
            .map_err(|e| format!("{e:#}"))
        };
        // Kept apart from the filters, the query nests no deeper for them.
        let deepest = nested(64, "name:checkout");
        assert_eq!(
            text(&deepest),
            Ok(vec![
                deepest.clone(),
                r#"service:"a (b)""#.to_owned(),
                "segment:true".to_owned()
            ])
        );
        for depth in [65, 400] {
            assert_eq!(
                text(&nested(depth, "name:checkout")),
                Err("the query has at most 64 opening parentheses and NOTs together".to_owned())
            );
        }
    });
}

#[test]
fn last_span_is_the_newest_end_of_a_project() {
    let end = end();
    let data = fixture::data("view-last-span", end);
    let r = reader(&data, 30, end + HOUR_NS);
    assert_eq!(r.last_span(1).unwrap(), Some(end));
    assert_eq!(r.last_span(2).unwrap(), Some(end - 1_700_000_000));
    assert_eq!(r.last_span(3).unwrap(), None);
    let v = serde_json::to_value(r.trace(&hex(&CHECKOUT), None, None).unwrap()).unwrap();
    assert_eq!(v["errors"][0]["title"], json!("deadlock in SELECT orders"));
}

#[test]
fn a_summary_names_the_root_the_failed_span_its_path_and_the_slowest() {
    let end = end();
    let data = fixture::data("view-summary", end);
    let r = reader(&data, 30, end + HOUR_NS);
    let s = r
        .summary(&hex(&CHECKOUT), end, Some(&hex(&SELECT)))
        .unwrap();
    let v = serde_json::to_value(&s).unwrap();
    assert_eq!(
        v,
        json!({
            "trace_id": hex(&CHECKOUT),
            "root": {"name": "POST /checkout", "service": "api", "duration_ms": 1_840.0, "status": "error"},
            "spans": 4,
            "error_span": {"id": hex(&SELECT), "name": "SELECT orders", "duration_ms": 1_500.0},
            "path": ["POST /checkout", "OrderService.place", "SELECT orders"],
            "slowest": [
                {"name": "POST /checkout", "duration_ms": 1_840.0},
                {"name": "OrderService.place", "duration_ms": 1_600.0},
                {"name": "SELECT orders", "duration_ms": 1_500.0},
                {"name": "GET /stock", "duration_ms": 30.0},
            ],
            "more": "get_trace",
        })
    );
    // A span the trace does not hold, or no span: no error_span, no path.
    let s = r.summary(&hex(&CHECKOUT), end, Some("zz")).unwrap();
    assert_eq!((s.error_span, s.path.len()), (None, 0));
    // A trace none of which is kept: its id and 0, nothing to ask for.
    let none = r.summary(&hex(&[0x77; 16]), end, None).unwrap();
    assert_eq!(
        serde_json::to_value(none).unwrap(),
        json!({"trace_id": hex(&[0x77; 16]), "spans": 0})
    );
    // web being removed: its span is neither counted nor named.
    fixture::remove(&data, 2, "web");
    let r = reader(&data, 30, end + HOUR_NS);
    let s = r.summary(&hex(&CHECKOUT), end, None).unwrap();
    assert_eq!((s.spans, s.slowest.len()), (3, 3));
}

#[test]
fn last_span_cut_before_it_found_one_is_an_error_not_none() {
    let end = end();
    let data = fixture::data("view-last-span-cut", end);
    let r = Reader::open(&data, Days::new(30).unwrap(), end + HOUR_NS)
        .unwrap()
        .with_budget(Duration::ZERO);
    // Out of time before the first batch: cut at the end of the newest
    // day, the one the root ends in.
    let day_ends = (end.div_euclid(DAY_NS) + 1) * DAY_NS - 1;
    assert_eq!(
        format!("{:#}", r.last_span(1).unwrap_err()),
        format!(
            "the read was cut at {} before it found a span",
            time::rfc3339(day_ends)
        )
    );
}

#[test]
fn a_sample_rate_reads_to_seven_significant_digits() {
    let r = super::SampleRate::of((0.1 * 0.3, 1.0));
    assert_eq!((r.low, r.high), (0.03, 1.0));
    let tiny = super::SampleRate::of((1.234_567_89e-9, 0.5));
    assert_eq!(tiny.low, 1.234_568e-9);
}

#[test]
fn stats_without_a_rate_say_why_in_their_note() {
    let end = end();
    let data = crate::test_support::scratch("view-stats-notes");
    let c = crate::store::open(&data).unwrap();
    crate::store::create_project(&c, "api").unwrap();
    crate::store::create_project(&c, "web").unwrap();
    // The root's day was made before Davy kept the rate.
    let root = super::super::store::dir(&data);
    let unrated = super::super::store::unrated();
    drop(crate::logs::store::open_day(&root, time::day_of(end), unrated).unwrap());
    fixture::write(&data, fixture::spans(end));
    let r = reader(&data, 30, end + HOUR_NS);
    let since = time::rfc3339(end - HOUR_NS);
    let window = (Some(since.as_str()), None);
    let note = |filter: &Filter<'_>| {
        let s = r.stats(None, window, filter, ("name", Sort::Count, 10));
        let v = serde_json::to_value(s.unwrap()).unwrap();
        (
            v["total"].clone(),
            v.get("sample_rate").cloned(),
            v["note"].clone(),
        )
    };
    assert_eq!(
        note(&Filter::default()),
        (json!(5), None, json!(super::search::NOTE_UNRATED))
    );
    let nothing = Filter {
        service: Some("nothing"),
        ..Filter::default()
    };
    assert_eq!(note(&nothing), (json!(0), None, json!(super::search::NOTE)));
}
