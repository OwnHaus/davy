//! The budget and size refusals of `trace_metric` items, which the HTTP
//! tests reach only through a whole request.

use super::*;
use crate::http::body::Budget;
use crate::metrics::sentry::CONTENT_TYPE;

const TRACE: &str = "5b8efff798038103d269b633813fc60c";
/// 2027-01-15 08:00:00 UTC, unix nanoseconds.
const NOW: i64 = 1_800_000_000_000_000_000;

fn metric(name: &str) -> String {
    format!(
        r#"{{"timestamp":1735120800.5,"trace_id":"{TRACE}","name":"{name}","type":"counter","value":1}}"#
    )
}

/// An envelope of one `trace_metric` item of `metrics`, its header saying
/// `content_type`.
fn envelope(content_type: &str, metrics: &[String]) -> Vec<u8> {
    format!(
        "{{}}\n{{\"type\":\"trace_metric\",\"item_count\":{},\"content_type\":\"{content_type}\"}}\n{{\"items\":[{}]}}\n",
        metrics.len(),
        metrics.join(",")
    )
    .into_bytes()
}

/// The refusals counted, emptying the gate.
fn refused(usage: &Counter) -> Vec<(&'static str, &'static str, i64)> {
    let mut refused: Vec<_> = (usage.gate().take().refused.into_iter())
        .map(|r| (r.reason, r.category, r.quantity))
        .collect();
    refused.sort_unstable();
    refused
}

fn two() -> Vec<String> {
    vec![metric("jobs"), metric("mails")]
}

#[test]
fn an_item_past_one_requests_memory_is_too_large() {
    let usage = Counter::default();
    let body = envelope(CONTENT_TYPE, &two());
    let (points, ..) = parse(
        &body,
        (1, &Refusals::default(), &Policy::default()),
        &mut Budget::new(1024).hold(),
        &usage,
        NOW,
    );
    assert_eq!(points, vec![]);
    assert_eq!(refused(&usage), vec![("davy_too_large", "trace_metric", 2)]);
}

#[test]
fn an_item_that_finds_the_budget_spent_is_busy() {
    let usage = Counter::default();
    let budget = Budget::new(1 << 20);
    let mut others = budget.hold();
    others.take(1 << 20).expect("the whole budget");
    let body = envelope(CONTENT_TYPE, &two());
    let refusals = Refusals::default();
    let (points, ..) = parse(
        &body,
        (1, &refusals, &Policy::default()),
        &mut budget.hold(),
        &usage,
        NOW,
    );
    assert_eq!(points, vec![]);
    assert_eq!(refused(&usage), vec![("davy_busy", "trace_metric", 2)]);
    assert_eq!(refusals.drain(i64::MAX).len(), 1, "marked refused");
    drop(others);
    let (points, ..) = parse(
        &body,
        (1, &Refusals::default(), &Policy::default()),
        &mut budget.hold(),
        &usage,
        NOW,
    );
    assert_eq!(points.len(), 2, "taken once the budget is back");
}

#[test]
fn an_item_past_max_item_is_too_large_unread() {
    let usage = Counter::default();
    let long = metric(&"a".repeat(MAX_ITEM));
    let body = envelope(CONTENT_TYPE, &[long]);
    let (points, ..) = parse(
        &body,
        (1, &Refusals::default(), &Policy::default()),
        &mut Budget::new(64 << 20).hold(),
        &usage,
        NOW,
    );
    assert_eq!(points, vec![]);
    assert_eq!(refused(&usage), vec![("davy_too_large", "trace_metric", 1)]);
}

#[test]
fn a_wrong_content_type_is_invalid_before_it_is_paid_for() {
    let usage = Counter::default();
    // Too little budget for the item: had it been paid for first, it
    // would be too large.
    let body = envelope("application/json", &two());
    let (points, ..) = parse(
        &body,
        (1, &Refusals::default(), &Policy::default()),
        &mut Budget::new(1024).hold(),
        &usage,
        NOW,
    );
    assert_eq!(points, vec![]);
    assert_eq!(refused(&usage), vec![("davy_invalid", "trace_metric", 2)]);
}

#[test]
fn a_number_out_of_range_refuses_its_whole_item() {
    // serde_json refuses `1e999` for the whole text, so its neighbours go
    // with it, as "Wire protocol" under "Metrics" says.
    let usage = Counter::default();
    let huge = metric("jobs").replace(r#""value":1"#, r#""value":1e999"#);
    let body = envelope(CONTENT_TYPE, &[metric("mails"), huge, metric("runs")]);
    let (points, ..) = parse(
        &body,
        (1, &Refusals::default(), &Policy::default()),
        &mut Budget::new(1 << 20).hold(),
        &usage,
        NOW,
    );
    assert_eq!(points, vec![]);
    assert_eq!(refused(&usage), vec![("davy_invalid", "trace_metric", 3)]);
}

#[test]
fn each_point_is_paid_for_beside_the_tree() {
    let metrics: Vec<String> = (0..200).map(|i| metric(&format!("m{i}"))).collect();
    let payload = format!(r#"{{"items":[{}]}}"#, metrics.join(","));
    let tree = 2 * heap::json(payload.as_bytes(), 0).expect("json");
    let priced = 2 * heap::json(payload.as_bytes(), POINT).expect("json");
    assert!(priced > tree + 8 * 1024, "{priced} vs {tree}");
    let body = envelope(CONTENT_TYPE, &metrics);
    for (budget, taken) in [(tree + 4096, 0), (priced + 4096, 200)] {
        let usage = Counter::default();
        let (points, ..) = parse(
            &body,
            (1, &Refusals::default(), &Policy::default()),
            &mut Budget::new(budget).hold(),
            &usage,
            NOW,
        );
        assert_eq!(points.len(), taken, "budget {budget}");
    }
}

#[test]
fn a_refusal_counts_on_the_day_of_the_servers_clock() {
    let usage = Counter::default();
    let body = envelope(CONTENT_TYPE, &two());
    let _ = parse(
        &body,
        (1, &Refusals::default(), &Policy::default()),
        &mut Budget::new(1024).hold(),
        &usage,
        NOW,
    );
    let days: Vec<String> = (usage.gate().take().refused.iter())
        .map(|r| r.day.to_string())
        .collect();
    assert_eq!(days, ["2027-01-15"]);
}

#[test]
fn an_envelope_refused_busy_counts_its_metrics_and_marks_its_minute() {
    let usage = Counter::default();
    let refusals = Refusals::default();
    let reader = Reader {
        usage: usage.clone(),
        project: 1,
        refusals: refusals.clone(),
        clock: Arc::new(|| NOW),
    };
    let body = envelope(CONTENT_TYPE, &two());
    let spent = Err((StatusCode::TOO_MANY_REQUESTS, "spent by a sibling".into()));
    let allowed = (&Limits::default(), &Policy::default());
    let read = reader.read(&body, &mut Budget::new(1 << 20).hold(), spent, allowed);
    assert!(read.is_err());
    assert_eq!(refused(&usage), vec![("davy_busy", "trace_metric", 2)]);
    assert_eq!(refusals.drain(i64::MAX).len(), 1, "marked refused");
}

/// Sentry's points meet the same cap: a new name past the 1,000 of a day
/// is counted refused as `davy_series_cap`, silently, as Sentry's answer
/// has no place for it.
#[test]
fn a_sentry_name_past_the_name_cap_is_refused_as_series_cap() {
    let usage = Counter::default();
    let metrics = Metrics::with([[1; 32], [2; 32], [3; 32]], Arc::new(|| NOW));
    let items: Vec<String> = (0..1_001).map(|i| metric(&format!("m{i}"))).collect();
    let body = envelope(CONTENT_TYPE, &items);
    let mut held = Budget::new(1 << 30).hold();
    let (points, ..) = parse(
        &body,
        (1, &Refusals::default(), &Policy::default()),
        &mut held,
        &usage,
        NOW,
    );
    let batch = Batch {
        points,
        noisy: Vec::new(),
    };
    let capped = metrics.cap_and_take(&usage, 1, batch, NOW).unwrap();
    assert_eq!((capped.refused, metrics.kept().len()), (1, 1_000));
    assert_eq!(
        refused(&usage),
        vec![("davy_series_cap", "trace_metric", 1)]
    );
}

/// A batch the queue refuses leaves the book as it was: its points are
/// counted once, under the queue's reason, and none as folded or past
/// the metric cap, so a retry the queue takes is counted once.
#[test]
fn a_batch_the_queue_refuses_leaves_the_book_untouched() {
    let usage = Counter::default();
    let metrics = Metrics::with([[1; 32], [2; 32], [3; 32]], Arc::new(|| NOW));
    let book = metrics.book();
    book.set_caps(crate::metrics::cap::Caps {
        projects: [(1, 100)].into(),
        ..Default::default()
    });
    let items: Vec<String> = (0..1_001).map(|i| metric(&format!("m{i}"))).collect();
    let body = envelope(CONTENT_TYPE, &items);
    let mut held = Budget::new(1 << 30).hold();
    let (points, ..) = parse(
        &body,
        (1, &Refusals::default(), &Policy::default()),
        &mut held,
        &usage,
        NOW,
    );
    assert_eq!(metrics.floor().read(0, 1 << 40), Some(true));
    let app_points = points.clone();
    let batch = |points| Batch {
        points,
        noisy: Vec::new(),
    };
    let refused_with = metrics.cap_and_take(&usage, 1, batch(points), NOW);
    assert!(matches!(
        refused_with,
        Err((MetricQueueError::LowDisk, 1_001))
    ));
    assert_eq!(book.kept(1), (0, 0), "nothing kept");
    assert_eq!(book.take_days(), vec![], "nothing counted");
    assert_eq!(book.warnings(), vec![], "nothing warned");
    assert_eq!(refused(&usage), vec![], "the caller counts the refusal");

    assert_eq!(metrics.floor().read(1 << 40, 1 << 40), Some(false));
    let capped = metrics
        .cap_and_take(&usage, 1, batch(app_points), NOW)
        .unwrap();
    assert_eq!((capped.folded, capped.refused), (900, 1));
    assert_eq!(book.kept(1), (100, 1_000));
    let days = book.take_days();
    assert_eq!((days[0].2.overflow, days[0].2.refused), (900, 1));
    assert_eq!(book.warnings(), vec![], "the warning went to the log");
    assert_eq!(
        refused(&usage),
        vec![("davy_series_cap", "trace_metric", 1)]
    );
}
