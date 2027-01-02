//! `davy metrics names` and `stats`: the flag, the JSON the tools answer,
//! the table with the sender's text made safe, and the refusals.

use super::*;
use crate::metrics::{
    Kind,
    read::MINUTE,
    stats::fixture::{NOW, counter, done, key, minute, segment},
    writer,
};
use crate::store;
use clap::Parser;
use std::path::Path;

/// A route with a bidi override, an escape and a newline.
const EVIL: &str = "\u{202e}/a\u{1b}[2J\nfake";

#[derive(Parser)]
struct Cli {
    #[command(flatten)]
    metrics: Metrics,
}

/// Project `api` with `req` by `/b` (5) and [`EVIL`] (1).
fn data(name: &str) -> PathBuf {
    let data = crate::test_support::scratch(name);
    store::create_project(&store::open(&data).unwrap(), "api").unwrap();
    let mut seg = segment(&writer::dir(&data), NOW, 1);
    let req = |r| key("req", Kind::Counter, "1", &[("route", r)]);
    minute(&mut seg, &req("/b"), NOW - 10 * MINUTE, &counter(5.0));
    minute(&mut seg, &req(EVIL), NOW - 10 * MINUTE, &counter(1.0));
    done(seg);
    data
}

/// `davy metrics <args>` over `data`: stdout, stderr, or the error.
fn run_args(data: &Path, args: &[&str]) -> Result<(String, String)> {
    let mut all = vec!["davy", args[0], "--data", data.to_str().unwrap()];
    all.extend(&args[1..]);
    let cli = Cli::try_parse_from(all)?;
    let (mut out, mut err) = (Vec::new(), Vec::new());
    run(&mut out, &mut err, &cli.metrics)?;
    Ok((String::from_utf8(out)?, String::from_utf8(err)?))
}

#[test]
fn each_command_needs_the_unstable_flag() {
    let data = data("cli-flag");
    for args in [
        &["names", "--project", "api"][..],
        &["stats", "req", "--project", "api", "--agg", "sum"],
    ] {
        let e = run_args(&data, args).unwrap_err();
        assert_eq!(e.to_string(), UNSTABLE);
    }
}

#[test]
fn json_is_what_the_tool_answers() {
    let data = data("cli-json");
    let (out, err) = run_args(
        &data,
        &[
            "names",
            "--project",
            "api",
            "--name",
            "req",
            "--json",
            "--unstable-metrics",
        ],
    )
    .unwrap();
    let call = NamesCall {
        project: "api".into(),
        name: Some("req".into()),
        ..NamesCall::default()
    };
    let tool = view::names(&data, &call, view::now_ns(), &budget()).unwrap();
    assert_eq!(out, format!("{}\n", text::json(&tool, false).unwrap()));
    assert!(out.contains(r"\u202e/a\u001b[2J\nfake"), "{out}");
    assert_eq!(err, "");

    let args = [
        "stats",
        "req",
        "--project",
        "api",
        "--agg",
        "sum",
        "--by",
        "route",
        "--where",
        "route!=/c",
        "--since",
        "1h",
        "--step",
        "none",
        "--limit",
        "5",
        "--json",
        "--unstable-metrics",
    ];
    let (out, _) = run_args(&data, &args).unwrap();
    let call = StatsCall {
        project: "api".into(),
        name: "req".into(),
        agg: "sum".into(),
        by: vec!["route".into()],
        filters: vec![view::where_arg("route!=/c").unwrap()],
        window: Window {
            since: Some("1h".into()),
            until: None,
        },
        step: Some("none".into()),
        limit: Some(5),
        ..StatsCall::default()
    };
    let tool = view::stats(&data, &call, view::now_ns(), &budget()).unwrap();
    assert_eq!(out, format!("{}\n", text::json(&tool, false).unwrap()));
}

#[test]
fn the_table_replaces_the_senders_control_and_bidi_characters() {
    let data = data("cli-table");
    let names = [
        "names",
        "--project",
        "api",
        "--name",
        "req",
        "--unstable-metrics",
    ];
    let (out, _) = run_args(&data, &names).unwrap();
    assert!(
        out.starts_with("2026-11-19T12:00:00Z to 2026-11-20T12:00:00Z: 1 metrics\n"),
        "{out}"
    );
    assert!(
        out.contains("req\tcounter\t1\t2 series\t2026-11-20\t\n"),
        "{out}"
    );
    assert!(
        out.contains("\u{fffd}/a\u{fffd}[2J\u{fffd}fake (1)"),
        "{out}"
    );
    let stats = [
        "stats",
        "req",
        "--project",
        "api",
        "--agg",
        "sum",
        "--by",
        "route",
        "--since",
        "1h",
        "--step",
        "none",
        "--unstable-metrics",
    ];
    let (out, _) = run_args(&data, &stats).unwrap();
    assert!(out.contains("route=/b\t5\n"), "{out}");
    assert!(
        out.contains("route=\u{fffd}/a\u{fffd}[2J\u{fffd}fake\t1\n"),
        "{out}"
    );
    assert!(
        !out.chars().any(|c| c == '\u{202e}' || c == '\u{1b}'),
        "{out}"
    );
}

#[test]
fn a_refusal_quotes_the_senders_text_escaped() {
    let data = data("cli-refuse");
    let e = run_args(
        &data,
        &["names", "--project", "no\u{1b}pe", "--unstable-metrics"],
    )
    .unwrap_err();
    assert_eq!(e.to_string(), r#"unknown project "no\u001bpe""#);
    let stats = [
        "stats",
        "req",
        "--project",
        "api",
        "--agg",
        "sum",
        "--where",
        "route",
        "--unstable-metrics",
    ];
    let e = run_args(&data, &stats).unwrap_err();
    assert_eq!(
        e.to_string(),
        r#"a where of "route": give key=value, key!=value, key=a,b or key=*"#
    );
    let stats = [
        "stats",
        "req",
        "--project",
        "api",
        "--agg",
        "sum",
        "--limit",
        "-1",
        "--unstable-metrics",
    ];
    let e = run_args(&data, &stats).unwrap_err();
    assert_eq!(e.to_string(), "a limit of -1: from 1 to 50");
}

/// A histogram's p99 answer without `--by`: one group whose total and
/// steps are bounds of each kind.
fn bounded() -> StatsAnswer {
    let group = view::GroupOut {
        key: serde_json::Map::new(),
        total: Some(2500.0),
        total_bound: Some("at_least"),
        values: vec![
            serde_json::json!(["2026-11-20T11:00:00Z", 2500.0, "at_least"]),
            serde_json::json!(["2026-11-20T11:15:00Z", 10.0, "at_most"]),
            serde_json::json!(["2026-11-20T11:30:00Z", 2500.0, "unbounded"]),
            serde_json::json!(["2026-11-20T11:45:00Z", 12.5]),
        ],
        exemplar: None,
    };
    StatsAnswer {
        name: "lat".into(),
        kind: Some("histogram"),
        unit: "ms".into(),
        agg: "p99",
        from: "2026-11-20T11:00:00Z".into(),
        to: "2026-11-20T12:00:00Z".into(),
        step: "15m",
        groups: vec![group],
        other: None,
        series: 1,
        rows: 4,
        partial: true,
        unscanned_to: None,
        overflow: 0,
        shared: false,
        writers: 1,
        from_buckets: None,
        no_buckets: 0,
        skipped: 0,
        at_least: vec!["p99"],
        at_most: Vec::new(),
        unbounded: Vec::new(),
        note: view::NOTE,
    }
}

#[test]
fn the_table_marks_bounds_and_needs_no_key_without_by() {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    print_stats(&mut out, &mut err, &bounded(), false).unwrap();
    let out = String::from_utf8(out).unwrap();
    let rows: Vec<&str> = out.lines().skip(1).collect();
    assert_eq!(
        rows,
        [
            "total\t≥ 2500",
            "  2026-11-20T11:00:00Z\t≥ 2500",
            "  2026-11-20T11:15:00Z\t≤ 10",
            "  2026-11-20T11:30:00Z\t~2500",
            "  2026-11-20T11:45:00Z\t12.5",
        ]
    );
    assert_eq!(
        String::from_utf8(err).unwrap(),
        "partial: the 5 s budget cut the read, so the answer may leave some out\n"
    );
}

#[test]
fn a_partial_answer_says_so_and_an_unsure_gauge_is_marked() {
    let gauge = view::MetricOut {
        name: "temp".into(),
        kind: "gauge",
        unit: "C".into(),
        series: 2,
        last_seen: "2026-11-20".into(),
        noisy: false,
        shared: None,
        overflow: false,
        keys: None,
    };
    let mut answer = NamesAnswer {
        from: "2026-11-19T12:00:00Z".into(),
        to: "2026-11-20T12:00:00Z".into(),
        metrics: vec![gauge],
        more: 0,
        partial: true,
        unscanned_to: None,
        skipped: 0,
        note: view::NOTE,
    };
    for json in [false, true] {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        print_names(&mut out, &mut err, &answer, json).unwrap();
        let (out, err) = (
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        );
        assert_eq!(
            err,
            "partial: the 5 s budget cut the read, so the answer may leave some out\n"
        );
        if !json {
            assert!(
                out.contains("temp\tgauge\tC\t2 series\t2026-11-20\tshared?\n"),
                "{out}"
            );
        }
    }
    answer.partial = false;
    let (mut out, mut err) = (Vec::new(), Vec::new());
    print_names(&mut out, &mut err, &answer, false).unwrap();
    assert_eq!(String::from_utf8(err).unwrap(), "");
}
