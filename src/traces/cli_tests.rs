//! `davy trace` and `davy traces` on the fixture of two projects.

use super::{Trace, Traces, duration_ms, show_trace, show_traces, trace, traces};
use crate::{
    retention::Days,
    time,
    traces::{
        AttrValue, hex,
        view::{
            Reader,
            fixture::{self, CHECKOUT, PLACE, ROOT, SELECT},
        },
    },
};
use clap::Parser;
use std::{path::Path, time::Duration};

const HOUR_NS: i64 = 3_600_000_000_000;

#[derive(Parser)]
struct One {
    #[command(flatten)]
    trace: Trace,
}

#[derive(Parser)]
struct Many {
    #[command(flatten)]
    traces: Traces,
}

/// The fixture an hour back, so the log writer's retention keeps its line.
fn data(name: &str) -> (std::path::PathBuf, i64) {
    let end = time::now_ns() - HOUR_NS;
    (fixture::data(name, end), end)
}

/// A reader of 30 days with an hour's budget, so a loaded machine cuts no
/// read short.
fn reader(data: &Path, now: i64) -> Reader {
    Reader::open(data, Days::new(30).unwrap(), now)
        .unwrap()
        .with_budget(Duration::from_secs(3_600))
}

fn args(data: &Path, extra: &[&str]) -> Vec<String> {
    let data = data.display().to_string();
    let base = ["davy", "--data", &data, "--unstable-traces"];
    base.iter().chain(extra).map(|s| (*s).to_owned()).collect()
}

fn one(r: &Reader, data: &Path, extra: &[&str]) -> (String, String) {
    let parsed = One::try_parse_from(args(data, extra)).unwrap();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    show_trace(&mut out, &mut err, r, &parsed.trace).unwrap();
    (
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

fn many(r: &Reader, data: &Path, extra: &[&str]) -> (String, String) {
    let parsed = Many::try_parse_from(args(data, extra)).unwrap();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    show_traces(&mut out, &mut err, r, &parsed.traces).unwrap();
    (
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

#[test]
fn a_trace_prints_as_an_indented_tree_with_its_error_and_its_log() {
    let (data, end) = data("cli-trace");
    let r = reader(&data, end + HOUR_NS);
    let (out, err) = one(&r, &data, &[&hex(&CHECKOUT)]);
    let lines: Vec<&str> = out.lines().collect();
    assert!(lines[0].starts_with(&format!("trace {} from ", hex(&CHECKOUT))));
    assert!(lines[0].ends_with(", 4 spans"), "{out}");
    assert_eq!(
        lines[1].split_whitespace().collect::<Vec<_>>(),
        ["0.0ms", "1840.0ms", "error", "api", "POST", "/checkout"]
    );
    assert!(
        lines[2].ends_with("110.0ms     30.0ms ok      web GET /stock"),
        "{out}"
    );
    assert!(lines[3].contains("  api OrderService.place"), "{out}");
    assert!(lines[4].contains("    api SELECT orders"), "{out}");
    assert!(
        lines[5].starts_with("error ")
            && lines[5].ends_with(&format!("span {}: deadlock in SELECT orders", hex(&SELECT))),
        "{out}"
    );
    assert!(
        lines[6].starts_with("log ") && lines[6].ends_with("warn  lock wait on orders"),
        "{out}"
    );
    assert_eq!(lines.len(), 7, "{out}");
    assert_eq!(err, "");
    let (json, _) = one(&r, &data, &[&hex(&CHECKOUT), "--json"]);
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(v["total"], 4);
    let (span, _) = one(&r, &data, &[&hex(&CHECKOUT), "--span", &hex(&SELECT)]);
    assert!(
        span.starts_with(&format!(
            "span {} of trace {} parent {}",
            hex(&SELECT),
            hex(&CHECKOUT),
            hex(&PLACE)
        )),
        "{span}"
    );
    assert!(
        span.contains("\n  db.statement=SELECT * FROM orders\n"),
        "{span}"
    );
}

#[test]
fn traces_print_spans_by_the_filters_and_stats_per_group() {
    let (data, end) = data("cli-traces");
    let r = reader(&data, end + HOUR_NS);
    let since = time::rfc3339(end - HOUR_NS);
    let failed = ["--since", &since, "--status", "error", "--order", "slowest"];
    let (out, _) = many(&r, &data, &failed);
    let ids: Vec<&str> = out
        .lines()
        .map(|l| l.split_whitespace().nth(6).unwrap())
        .collect();
    assert_eq!(ids, [hex(&ROOT), hex(&SELECT)], "{out}");
    let slow = [
        "--since",
        &since,
        "--min-duration",
        "1.55s",
        "--service",
        "api",
        "--json",
    ];
    let (out, _) = many(&r, &data, &slow);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["spans"].as_array().unwrap().len(), 2, "{out}");
    let (out, err) = many(
        &r,
        &data,
        &["--since", &since, "--stats", "--sort", "count"],
    );
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(
        lines[0],
        "3 spans, 0 in other values, 0 without the field, kept at a rate of 1"
    );
    assert!(lines[2].starts_with("GET /stock\t2\t0\t0\t"), "{out}");
    assert!(err.contains("never scaled"), "{err}");
    let every = [
        "--since",
        &since,
        "--stats",
        "--all-spans",
        "--by",
        "service",
        "--json",
    ];
    let (out, _) = many(&r, &data, &every);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["total"], 5);
    assert!(Many::try_parse_from(args(&data, &["--stats", "--limit", "5"])).is_err());
    assert!(Many::try_parse_from(args(&data, &["--all-spans"])).is_err());
}

#[test]
fn spans_are_read_only_with_the_flag_and_never_of_a_removed_project() {
    let (data, end) = data("cli-traces-refused");
    let path = data.display().to_string();
    let bare = Many::try_parse_from(["davy", "--data", &path]).unwrap();
    let e = traces(&mut Vec::new(), &mut Vec::new(), &bare.traces).unwrap_err();
    assert!(e.to_string().contains("--unstable-traces"), "{e}");
    let bare = One::try_parse_from(["davy", "--data", &path, &hex(&CHECKOUT)]).unwrap();
    let e = trace(&mut Vec::new(), &mut Vec::new(), &bare.trace).unwrap_err();
    assert!(e.to_string().contains("--unstable-traces"), "{e}");
    fixture::remove(&data, 2, "web");
    let r = reader(&data, end + HOUR_NS);
    let parsed = Many::try_parse_from(args(&data, &["--project", "web"])).unwrap();
    let e = show_traces(&mut Vec::new(), &mut Vec::new(), &r, &parsed.traces).unwrap_err();
    assert!(e.to_string().contains("is being removed"), "{e}");
    let (out, _) = one(&r, &data, &[&hex(&CHECKOUT)]);
    assert!(out.contains(", 3 spans") && !out.contains("web"), "{out}");
}

#[test]
fn a_min_duration_takes_a_unit_or_milliseconds() {
    assert_eq!(duration_ms("200ms"), Ok(200.0));
    assert_eq!(duration_ms("2s"), Ok(2_000.0));
    assert_eq!(duration_ms("1.5"), Ok(1.5));
    assert_eq!(duration_ms("500us"), Ok(0.5));
    assert!(duration_ms("2d").is_err());
    assert!(duration_ms("ms").is_err());
}

#[test]
fn a_query_past_the_limits_is_refused_as_the_log_search_refuses_it() {
    use crate::test_support::{nested, on_serve_stack};
    let (data, end) = data("cli-traces-limits");
    on_serve_stack(|| {
        let r = reader(&data, end + HOUR_NS);
        let refused = |query: String, stats: bool| {
            let mut extra = vec![query];
            if stats {
                extra.push("--stats".into());
            }
            let extra: Vec<&str> = extra.iter().map(String::as_str).collect();
            let parsed = Many::try_parse_from(args(&data, &extra)).unwrap();
            let e = show_traces(&mut Vec::new(), &mut Vec::new(), &r, &parsed.traces);
            format!("{:#}", e.unwrap_err())
        };
        for stats in [false, true] {
            assert_eq!(
                refused("a".repeat(1_001), stats),
                "the query has at most 1000 characters"
            );
            assert_eq!(
                refused(nested(65, "checkout"), stats),
                "the query has at most 64 opening parentheses and NOTs together"
            );
        }
    });
}

#[test]
fn an_error_with_a_span_id_that_is_none_prints_a_dash() {
    let (data, end) = data("cli-trace-odd-span");
    fixture::event(&data, end, 2, &serde_json::json!(42));
    fixture::event(&data, end, 3, &serde_json::json!("\u{1b}[31mred"));
    let r = reader(&data, end + HOUR_NS);
    let (out, _) = one(&r, &data, &[&hex(&CHECKOUT)]);
    let spans: Vec<&str> = out
        .lines()
        .filter(|l| l.starts_with("error "))
        .map(|l| l.split_once(" span ").unwrap().1)
        .collect();
    assert_eq!(
        spans,
        [
            format!("{}: deadlock in SELECT orders", hex(&SELECT)),
            "-: odd span id two".to_owned(),
            "-: odd span id three".to_owned(),
        ]
    );
}

#[test]
fn stats_kept_at_two_rates_print_both() {
    let (data, end) = data("cli-traces-rates");
    // A segment of another trace whose SDK sampled it at 0.1.
    let mut sampled = fixture::spans(end).swap_remove(4);
    (sampled.trace_id, sampled.span_id) = ([0x6d; 16], [6; 8]);
    sampled.end = end - 30_000_000_000;
    let rate = (crate::traces::SAMPLE_RATE.into(), AttrValue::Float(0.1));
    sampled.attributes = vec![rate];
    fixture::write(&data, vec![sampled]);
    let r = reader(&data, end + HOUR_NS);
    let since = time::rfc3339(end - HOUR_NS);
    let (out, _) = many(&r, &data, &["--since", &since, "--stats"]);
    assert_eq!(
        out.lines().next(),
        Some("4 spans, 0 in other values, 0 without the field, kept at a rate of 0.1 to 1"),
        "{out}"
    );
}
