//! The budget and size refusals of `trace_metric` items, which the HTTP
//! tests reach only through a whole request.

use super::*;
use crate::http::body::Budget;
use crate::metrics::sentry::CONTENT_TYPE;

const TRACE: &str = "5b8efff798038103d269b633813fc60c";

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
    let points = parse(&body, 1, &mut Budget::new(1024).hold(), &usage);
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
    let points = parse(&body, 1, &mut budget.hold(), &usage);
    assert_eq!(points, vec![]);
    assert_eq!(refused(&usage), vec![("davy_busy", "trace_metric", 2)]);
    drop(others);
    let points = parse(&body, 1, &mut budget.hold(), &usage);
    assert_eq!(points.len(), 2, "taken once the budget is back");
}

#[test]
fn an_item_past_max_item_is_too_large_unread() {
    let usage = Counter::default();
    let long = metric(&"a".repeat(MAX_ITEM));
    let body = envelope(CONTENT_TYPE, &[long]);
    let points = parse(&body, 1, &mut Budget::new(64 << 20).hold(), &usage);
    assert_eq!(points, vec![]);
    assert_eq!(refused(&usage), vec![("davy_too_large", "trace_metric", 1)]);
}

#[test]
fn a_wrong_content_type_is_invalid_before_it_is_paid_for() {
    let usage = Counter::default();
    // Too little budget for the item: had it been paid for first, it
    // would be too large.
    let body = envelope("application/json", &two());
    let points = parse(&body, 1, &mut Budget::new(1024).hold(), &usage);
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
    let points = parse(&body, 1, &mut Budget::new(1 << 20).hold(), &usage);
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
        let points = parse(&body, 1, &mut Budget::new(budget).hold(), &usage);
        assert_eq!(points.len(), taken, "budget {budget}");
    }
}
