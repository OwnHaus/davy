use super::*;
use crate::{
    event::{ErrorEvent, Timestamp},
    store,
    test_support::scratch,
    traces::{AttrValue, SAMPLE_RATE, Span, SpanKind, SpanSource, SpanStatus, view::fixture},
};
use clap::{CommandFactory, Parser};
use rusqlite::params;
use serde_json::json;
use std::{path::Path, time::Duration};

/// 2025-11-20 and 22 at 00:00 UTC, the first and last day of the window,
/// in unix milliseconds.
const DAY1: Timestamp = 1_763_596_800_000;
const DAY3: Timestamp = DAY1 + 2 * D;
const H: Timestamp = 3_600_000;
const D: Timestamp = 86_400_000;
const MS_NS: i64 = 1_000_000;
/// 2025-11-23 at 01:00 UTC, an hour after the window, in nanoseconds.
const NOW: i64 = (DAY3 + D + H) * MS_NS;
const WINDOW: [&str; 4] = [
    "--since",
    "2025-11-20T00:00:00Z",
    "--until",
    "2025-11-23T00:00:00Z",
];
const PERCENTILES: &str =
    "Percentiles are within 1% and counts are of the spans stored, never scaled.";
const FEW: &str = "p95_ms is left out of a cohort with fewer than 20 spans and p99_ms of one with fewer than 100, as by nearest rank they would be its longest span.";

#[derive(Parser)]
struct Cli {
    #[command(flatten)]
    compare: Args,
}

/// Entry span `n` of `shop` and `release`, `ms` long, ending on
/// 2025-11-22 at 12:00 plus `n` ms, failed for every tenth.
fn span(n: u32, release: &str, ms: u64) -> Span {
    let id = n.to_le_bytes();
    let mut trace_id = [0; 16];
    trace_id[..4].copy_from_slice(&id);
    let mut span_id = [1; 8];
    span_id[..4].copy_from_slice(&id);
    Span {
        project_id: 1,
        trace_id,
        span_id,
        parent_span_id: None,
        end: (DAY3 + 12 * H) * MS_NS + i64::from(n) * MS_NS,
        duration: ms * 1_000_000,
        name: "GET /".into(),
        op: None,
        service: Some("api".into()),
        kind: SpanKind::Server,
        status: if n.is_multiple_of(10) {
            SpanStatus::Error
        } else {
            SpanStatus::Ok
        },
        segment: true,
        source: SpanSource::SpanV2,
        attributes: vec![
            ("sentry.release".into(), AttrValue::Str(release.into())),
            (SAMPLE_RATE.into(), AttrValue::Float(1.0)),
        ],
        resource: None,
    }
}

/// 30 spans of `1.5.0`, 1 to 30 ms, and 5 of `1.4.0`, 10 ms each.
fn spans() -> Vec<Span> {
    let mut spans: Vec<Span> = (1..=30).map(|i| span(i, "1.5.0", i.into())).collect();
    spans.extend((1..=5).map(|i| span(200 + i, "1.4.0", 10)));
    spans
}

/// A data directory with the project `shop`: errors, sessions and users
/// of `1.5.0` and `1.4.0`, and [`spans`] when `hot`.
fn data(name: &str, hot: bool) -> PathBuf {
    let data = scratch(name);
    let c = store::open(&data).unwrap();
    store::create_project(&c, "shop").unwrap();
    let events = [
        (DAY3 + H, "1.5.0", "error", "boom\x1b[2J"), // issue 1
        (DAY3 + H, "1.5.0", "error", "boom\x1b[2J"),
        (DAY3 + 2 * H, "1.5.0", "warning", "slow"), // issue 2
        (DAY1 + 5 * H, "1.4.0", "fatal", "crash"),  // issue 3
    ];
    for (i, (at, release, level, message)) in events.into_iter().enumerate() {
        let raw = json!({
            "event_id": format!("{:032x}", i + 1),
            "message": message,
            "level": level,
            "release": release,
            "environment": "production",
        });
        let e = ErrorEvent {
            timestamp: at,
            received_at: at,
            ..ErrorEvent::parse(raw).unwrap()
        };
        store::insert(&c, 1, &e).unwrap();
    }
    let sessions = [
        (DAY3 + H, "1.5.0", [10, 2, 1, 0]),
        (DAY1 + H, "1.4.0", [4, 0, 0, 0]),
    ];
    for (hour, release, n) in sessions {
        c.execute(
            "INSERT INTO release_sessions VALUES (1, ?1, ?2, 'production', ?3, ?4, ?5, ?6)",
            params![hour, release, n[0], n[1], n[2], n[3]],
        )
        .unwrap();
    }
    for (user, flags) in [(1, 0), (2, 0), (3, 0), (4, 2 | 4)] {
        c.execute(
            "INSERT INTO release_users VALUES (?1, 1, '1.5.0', 'production', ?2, ?3)",
            params![DAY3, user, flags],
        )
        .unwrap();
    }
    if hot {
        fixture::write(&data, spans());
    }
    data
}

/// A budget never spent.
fn ample() -> Budget {
    let hour = Duration::from_secs(3_600);
    Budget {
        sqlite: hour,
        spans: hour,
    }
}

/// What `davy compare --unstable-compare --data DATA` with `args` prints
/// to stdout and stderr, at [`NOW`] with `budget`.
fn run_with(data: &Path, args: &[&str], budget: Budget) -> Result<(String, String)> {
    let fixed = [
        "davy",
        "--unstable-compare",
        "--data",
        data.to_str().unwrap(),
    ];
    let cli = Cli::try_parse_from(fixed.iter().chain(args)).unwrap();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    show(&mut out, &mut err, &cli.compare, NOW, budget)?;
    Ok((String::from_utf8(out)?, String::from_utf8(err)?))
}

/// [`run_with`] over the window, with an ample budget.
fn run(data: &Path, args: &[&str]) -> (String, String) {
    run_with(data, &[args, &WINDOW].concat(), ample()).unwrap()
}

#[test]
fn the_table_has_a_column_per_cohort_and_a_row_per_number() {
    let data = data("compare-cli-table", true);
    let (out, err) = run(&data, &["release", "1.5.0", "1.4.0", "--project", "shop"]);
    // No row of p99_ms, which no cohort has; a control character of a
    // title is replaced.
    assert_eq!(
        out,
        "shop, 2025-11-20T00:00:00Z to 2025-11-23T00:00:00Z, 72 hours, users of 2025-11-20 to 2025-11-22, spans kept at a rate of 1\n\
         release\t1.5.0\t1.4.0\n\
         seen.from\t2025-11-22T01:00:00Z\t2025-11-20T01:00:00Z\n\
         seen.to\t2025-11-22T02:00:00Z\t2025-11-20T05:00:00Z\n\
         errors.events\t3\t1\n\
         errors.errors\t2\t1\n\
         errors.per_hour\t0.04\t0.01\n\
         errors.per_1k_sessions\t300\t250\n\
         errors.issues\t2\t1\n\
         errors.top_issues.1\t1 (2 events, only here)\t3 (1 event, only here)\n\
         errors.top_issues.2\t2 (1 event, only here)\t-\n\
         sessions.started\t10\t4\n\
         sessions.errored\t2\t0\n\
         sessions.crashed\t1\t0\n\
         sessions.abnormal\t0\t0\n\
         sessions.crash_free\t90\t100\n\
         sessions.errored_share\t20\t0\n\
         users.users\t4\t-\n\
         users.errored_users\t1\t-\n\
         users.crashed_users\t1\t-\n\
         users.crash_free_users\t75\t-\n\
         spans.count\t30\t5\n\
         spans.errors\t3\t0\n\
         spans.error_rate\t0.1\t0\n\
         spans.p50_ms\t14.976\t10\n\
         spans.p95_ms\t28.787\t-\n\
         spans.max_ms\t30\t10\n\
         issue 1: boom\u{fffd}[2J\n\
         issue 2: slow\n\
         issue 3: crash\n"
    );
    assert_eq!(err, format!("{PERCENTILES}\n{FEW}\n"));
}

#[test]
fn distribution_adds_a_row_per_bin() {
    let data = data("compare-cli-bins", true);
    let args = [
        "release",
        "1.5.0",
        "1.4.0",
        "--project",
        "shop",
        "--distribution",
    ];
    let (out, _) = run(&data, &args);
    let bins: Vec<&str> = out.lines().filter(|l| l.starts_with("bins ")).collect();
    assert_eq!(bins.len(), 24);
    assert_eq!(bins[0], "bins 0.983694..1.129955 ms\t1\t0");
    assert_eq!(bins[16], "bins 9.591346..11.017441 ms\t2\t5");
    assert_eq!(bins[23], "bins 25.815951..30.247501 ms\t5\t0");
    let total = |cell: usize| -> u64 {
        let counts = bins.iter().map(|b| b.split('\t').nth(cell).unwrap());
        counts.map(|n| n.parse::<u64>().unwrap()).sum()
    };
    assert_eq!((total(1), total(2)), (30, 5));
}

#[test]
fn what_a_read_left_out_goes_to_stderr() {
    let hot = data("compare-cli-notes", true);
    let releases = ["release", "1.5.0", "9.9.9", "--project", "shop"];
    let nothing = "nothing in any source matched \"9.9.9\"";
    let rest = ": a value matches byte for byte, case included, and release_health and span_stats list the values to compare.";
    let kept_2_days = [&releases[..], &["--error-retention-days", "2"]].concat();
    let (_, err) = run(&hot, &kept_2_days);
    let from = "errors from 2025-11-21T01:00:00Z, as nothing older is kept\n\
        sessions from 2025-11-21T01:00:00Z, as nothing older is kept";
    assert_eq!(
        err,
        format!("{from}\n{PERCENTILES}\n{FEW}\n{nothing}{rest}\n")
    );
    // Enough users that their count runs past the progress handler's steps.
    let c = store::open(&hot).unwrap();
    for user in 100..=1_100 {
        c.execute(
            "INSERT INTO release_users VALUES (?1, 1, '1.5.0', 'production', ?2, 0)",
            params![DAY3, user],
        )
        .unwrap();
    }
    let spent = Budget {
        sqlite: Duration::ZERO,
        spans: Duration::ZERO,
    };
    let (_, err) = run_with(&hot, &[&releases[..], &WINDOW].concat(), spent).unwrap();
    // Only the span read reads a store that can stop it.
    let cut = "cut by the budget: errors up to 2025-11-23T00:00:00Z may be missing\n\
        cut by the budget: sessions up to 2025-11-23T00:00:00Z may be missing\n\
        cut by the budget or the store: spans up to 2025-11-22T23:59:59.999999999Z may be missing";
    let users = "users are left out of every cohort: counting them took longer than the 1 s the errors, sessions and users have, and a shorter window brings them back.";
    // Nothing was read, so neither value matched.
    let unread = "nothing in any source matched \"1.5.0\", \"9.9.9\" in what was read before a budget ran out";
    assert_eq!(
        err,
        format!("{cut}\n{PERCENTILES}\n{users}\n{unread}{rest}\n")
    );
    let cold = data("compare-cli-cold", false);
    crate::traces::store::write_cold(
        &crate::traces::store::dir(&cold),
        spans(),
        time::day_of(DAY3 * MS_NS),
    );
    let (_, err) = run(&cold, &releases);
    let (line, notes) = err.split_once('\n').unwrap();
    let read =
        "cold spans from 2025-11-22T00:00:00Z to 2025-11-22T23:59:59.999999999Z: 35 rows read in ";
    let scan_ms = line.strip_prefix(read).and_then(|l| l.strip_suffix(" ms"));
    assert!(
        scan_ms.is_some_and(|ms| ms.parse::<u64>().is_ok()),
        "{line}"
    );
    assert_eq!(notes, format!("{PERCENTILES}\n{FEW}\n{nothing}{rest}\n"));
    // A cut of the cold spans is said once, by the cold line, with why.
    let (_, err) = run_with(&cold, &[&releases[..], &WINDOW].concat(), spent).unwrap();
    let lines: Vec<&str> = err.lines().collect();
    let (cold_read, cold_cut) = (
        "cold spans from 2025-11-22T00:00:00Z to 2025-11-22T23:59:59.999999999Z: 0 rows read in ",
        " ms; the time budget ran out, so spans up to 2025-11-22T23:59:59.999999999Z may be missing",
    );
    let scan_ms = lines[2]
        .strip_prefix(cold_read)
        .and_then(|l| l.strip_suffix(cold_cut));
    assert!(scan_ms.is_some_and(|ms| ms.parse::<u64>().is_ok()), "{err}");
    let unread = "nothing in any source matched \"9.9.9\" in what was read before a budget ran out";
    assert_eq!(
        [&lines[..2], &lines[3..]].concat().join("\n"),
        format!(
            "{}\n{PERCENTILES}\n{unread}{rest}",
            &cut[..cut.rfind('\n').unwrap()]
        )
    );
}

#[test]
fn json_prints_the_answer_alone() {
    let data = data("compare-cli-json", true);
    let args = ["release", "1.5.0", "9.9.9", "--project", "shop", "--json"];
    let (out, err) = run(&data, &args);
    let question = Question::parse(
        "release",
        Some("shop".into()),
        Some(vec!["1.5.0".into(), "9.9.9".into()]),
    )
    .unwrap();
    let call = Call {
        question: &question,
        window: Window::parse(Some(WINDOW[1]), Some(WINDOW[3]), NOW).unwrap(),
        segment: true,
        distribution: false,
    };
    let v = view::build(&data, &call, Defaults::default(), NOW, ample()).unwrap();
    assert_eq!(out, format!("{}\n", text::json(&v, false).unwrap()));
    assert_eq!(err, "", "the notes are in the JSON");
}

#[test]
fn without_the_flag_it_refuses() {
    let data = data("compare-cli-off", true);
    let fixed = ["davy", "--data", data.to_str().unwrap(), "release", "1.5.0"];
    let cli = Cli::try_parse_from(fixed.iter().chain(&WINDOW)).unwrap();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let refused = show(&mut out, &mut err, &cli.compare, NOW, ample()).unwrap_err();
    assert_eq!(
        refused.to_string(),
        "davy compare is not finished, so it is off in this release"
    );
    assert!(out.is_empty() && err.is_empty());
}

#[test]
fn help_names_every_flag_but_the_unstable_one() {
    let help = Cli::command().render_long_help().to_string();
    for flag in [
        "<DIMENSION>",
        "[VALUES]...",
        "--project",
        "--since",
        "--until",
        "--all-spans",
        "--distribution",
        "--json",
        "--error-retention-days",
        "--max-error-retention-days",
        "--trace-retention-days",
        "A value that starts with - goes after --",
    ] {
        assert!(help.contains(flag), "{flag} in {help}");
    }
    assert!(!help.contains("unstable"), "{help}");
}

/// The error of `davy compare` with `args` over the window.
fn refusal(data: &Path, args: &[&str]) -> String {
    let refused = run_with(data, &[args, &WINDOW].concat(), ample()).unwrap_err();
    format!("{refused:#}")
}

#[test]
fn the_cli_reads_the_retention_the_server_recorded() {
    let data = data("compare-cli-recorded", true);
    let served = Defaults {
        errors: Days::new(2).unwrap(),
        traces: Days::new(1).unwrap(),
        ..Defaults::default()
    };
    retention::recorded::record(&store::open(&data).unwrap(), served).unwrap();
    let args = ["release", "1.5.0", "1.4.0", "--project", "shop", "--json"];
    let (out, err) = run(&data, &args);
    // What compare_cohorts answers on a server started with those flags.
    let question = Question::parse(
        "release",
        Some("shop".into()),
        Some(vec!["1.5.0".into(), "1.4.0".into()]),
    )
    .unwrap();
    let call = Call {
        question: &question,
        window: Window::parse(Some(WINDOW[1]), Some(WINDOW[3]), NOW).unwrap(),
        segment: true,
        distribution: false,
    };
    let v = view::build(&data, &call, served, NOW, ample()).unwrap();
    assert_eq!(out, format!("{}\n", text::json(&v, false).unwrap()));
    assert_eq!(err, "");
    let from = v.from.as_ref().unwrap();
    assert_eq!(from.errors.as_deref(), Some("2025-11-21T01:00:00Z"));
    // A flag wins over what the server recorded.
    let flagged = [&args[..], &["--error-retention-days", "36500"]].concat();
    let (out, _) = run(&data, &flagged);
    let answer: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        answer["from"]["errors"],
        serde_json::Value::Null,
        "{answer}"
    );
    assert_eq!(answer["from"]["spans"], "2025-11-22T00:00:00Z", "{answer}");
}

#[test]
fn a_source_that_keeps_none_of_the_window_says_so() {
    let data = data("compare-cli-none-kept", true);
    let args = [
        "release",
        "1.5.0",
        "1.4.0",
        "--project",
        "shop",
        "--since",
        "2025-11-20T00:00:00Z",
        "--until",
        "2025-11-21T00:00:00Z",
        "--error-retention-days",
        "1",
        "--trace-retention-days",
        "1",
    ];
    let (out, err) = run_with(&data, &args, ample()).unwrap();
    assert!(
        out.starts_with("shop, 2025-11-20T00:00:00Z to 2025-11-21T00:00:00Z, 24 hours\n"),
        "{out}"
    );
    assert_eq!(
        err,
        format!(
            "errors: none of the window is kept\n\
             sessions: none of the window is kept\n\
             spans: none of the window is kept\n\
             {PERCENTILES}\n\
             no source keeps any of the window, so nothing matched \"1.5.0\", \"1.4.0\": retention deleted what is older, and a later since reads what is kept.\n"
        )
    );
}

#[test]
fn a_window_of_one_hour_says_hour() {
    let data = data("compare-cli-hour", true);
    let args = [
        "release",
        "1.5.0",
        "1.4.0",
        "--project",
        "shop",
        "--since",
        "2025-11-22T12:00:00Z",
        "--until",
        "2025-11-22T12:00:00Z",
    ];
    let (out, _) = run_with(&data, &args, ample()).unwrap();
    let heading = out.lines().next().unwrap();
    assert!(
        heading.starts_with("shop, 2025-11-22T12:00:00Z to 2025-11-22T13:00:00Z, 1 hour,"),
        "{heading}"
    );
}

#[test]
fn json_keeps_stderr_empty_when_a_budget_cuts_the_read() {
    let data = data("compare-cli-json-cut", true);
    let spent = Budget {
        sqlite: Duration::ZERO,
        spans: Duration::ZERO,
    };
    let args = ["release", "1.5.0", "1.4.0", "--project", "shop", "--json"];
    let (out, err) = run_with(&data, &[&args[..], &WINDOW].concat(), spent).unwrap();
    let answer: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert!(answer["unscanned_to"]["errors"].is_string(), "{answer}");
    assert_eq!(err, "", "the cut is in the JSON");
}

#[test]
fn a_control_character_never_reaches_the_terminal() {
    let data = data("compare-cli-control", true);
    let (out, err) = run(
        &data,
        &["release", "1.5\x1b[2J", "1.4.0", "--project", "shop"],
    );
    assert!(out.contains("release\t1.5\u{fffd}[2J\t1.4.0\n"), "{out}");
    assert!(
        err.contains("nothing in any source matched \"1.5\\u{1b}[2J\""),
        "{err}"
    );
    assert!(!out.contains('\x1b') && !err.contains('\x1b'));
    let refused = refusal(
        &data,
        &["attributes.a\x1bcb", "x", "y", "--project", "shop"],
    );
    assert_eq!(
        refused,
        "cannot compare by an attribute path holding '\\u{1b}': a path holds no control character"
    );
}

#[test]
fn a_refusal_of_the_question_or_a_flag_says_what_to_give() {
    let data = data("compare-cli-refusals", true);
    assert_eq!(
        refusal(&data, &["release", "1.5.0", "--project", "shop"]),
        "compare_cohorts takes 2 to 6 values and got 1"
    );
    assert_eq!(
        refusal(&data, &["service", "a", "b"]),
        "project is required for the dimension service: give the project's slug, or compare projects with dimension project"
    );
    let flags = ["release", "1.5.0", "1.4.0", "--project", "shop"];
    for flag in ["--error-retention-days", "--trace-retention-days"] {
        assert_eq!(
            refusal(&data, &[&flags[..], &[flag, "0"]].concat()),
            format!("{flag}: retention is 1 to 36500 days, not 0")
        );
    }
}

#[test]
fn projects_compare_side_by_side() {
    let data = data("compare-cli-projects", true);
    store::create_project(&store::open(&data).unwrap(), "api").unwrap();
    let (out, err) = run(&data, &["project", "shop", "api"]);
    // Projects never share an issue, so whether one is only here is
    // left out.
    assert_eq!(
        out,
        "projects, 2025-11-20T00:00:00Z to 2025-11-23T00:00:00Z, 72 hours, users of 2025-11-20 to 2025-11-22, spans kept at a rate of 1\n\
         project\tshop\tapi\n\
         seen.from\t2025-11-20T01:00:00Z\t-\n\
         seen.to\t2025-11-22T02:00:00Z\t-\n\
         errors.events\t4\t0\n\
         errors.errors\t3\t0\n\
         errors.per_hour\t0.06\t0\n\
         errors.per_1k_sessions\t285.71\t-\n\
         errors.issues\t3\t0\n\
         errors.top_issues.1\t1 (2 events, only here: -)\t-\n\
         errors.top_issues.2\t2 (1 event, only here: -)\t-\n\
         errors.top_issues.3\t3 (1 event, only here: -)\t-\n\
         sessions.started\t14\t0\n\
         sessions.errored\t2\t0\n\
         sessions.crashed\t1\t0\n\
         sessions.abnormal\t0\t0\n\
         sessions.crash_free\t92.85\t-\n\
         sessions.errored_share\t14.28\t-\n\
         users.users\t4\t-\n\
         users.errored_users\t1\t-\n\
         users.crashed_users\t1\t-\n\
         users.crash_free_users\t75\t-\n\
         spans.count\t35\t0\n\
         spans.errors\t3\t0\n\
         spans.error_rate\t0.0857\t0\n\
         spans.p50_ms\t13.037\t-\n\
         spans.p95_ms\t28.787\t-\n\
         spans.max_ms\t30\t-\n\
         issue 1: boom\u{fffd}[2J\n\
         issue 2: slow\n\
         issue 3: crash\n"
    );
    assert_eq!(
        err,
        format!(
            "{PERCENTILES}\n{FEW}\nnothing in any source matched \"api\": a value matches byte for byte, case included, and release_health and span_stats list the values to compare.\n"
        )
    );
}

#[test]
fn an_issue_cell_tells_only_here_unknown_from_shared() {
    let cell = |only_here| {
        issue(&TopIssue {
            id: 7,
            title: "boom".into(),
            events: 2,
            only_here,
        })
    };
    assert_eq!(cell(Some(true)), "7 (2 events, only here)");
    assert_eq!(cell(Some(false)), "7 (2 events)");
    assert_eq!(cell(None), "7 (2 events, only here: -)");
}
