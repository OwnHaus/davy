//! The span quota and spike rate: every project has the server's default
//! quota unless it sets its own, and the status shows spans only for a
//! project that sets them or sent spans today.

use super::*;
use crate::{
    store,
    usage::{Count, Row},
};
use jiff::civil::date;
use std::collections::HashMap;

/// 2026-11-26 12:00 UTC.
const NOON: i64 = 1_795_694_400_000_000_000;
/// 2026-11-26 00:00 UTC, in unix ms, the day of `client_reports`.
const DAY_MS: i64 = 1_795_651_200_000;

fn spans(quota: SpanQuota) -> Settings {
    Settings {
        spans: quota,
        ..Settings::default()
    }
}

#[test]
fn the_default_span_quota_holds_for_a_project_without_its_own() {
    let g = Gate::default();
    g.used(1, Signal::Spans, Count::new(4_999_999, 1), NOON);
    assert_eq!(g.limits(1, NOON).quota, [false, false, false, false]);
    g.used(1, Signal::Spans, Count::new(1, 1), NOON);
    let l = g.limits(1, NOON);
    assert_eq!(l.quota, [false, false, true, false]);
    assert_eq!(l.reason(Signal::Spans), "davy_quota");
    assert!(!l.blocks(Signal::Errors) && !l.blocks(Signal::Logs));
}

#[test]
fn the_default_span_quota_alerts_a_project_without_settings() {
    let g = Gate::default();
    g.set_span_default(Some(10));
    g.used(1, Signal::Spans, Count::new(8, 1), NOON);
    g.used(1, Signal::Spans, Count::new(2, 1), NOON);
    let alerts: Vec<_> = (g.take().alerts.into_iter())
        .map(|a| (a.project, a.signal, a.crossed.name(), a.used, a.quota))
        .collect();
    assert_eq!(alerts, [(1, Signal::Spans, "reached", 10, 10)]);
}

#[test]
fn the_server_default_and_a_projects_own_span_quota_decide_in_that_order() {
    let g = Gate::default();
    g.set_span_default(Some(10));
    let own = HashMap::from([(2, spans(SpanQuota::Off)), (3, spans(SpanQuota::Count(20)))]);
    g.load(own, NOON);
    for project in [1, 2, 3] {
        g.used(project, Signal::Spans, Count::new(10, 1), NOON);
    }
    let refusing = |p| g.limits(p, NOON).quota[2];
    assert_eq!(
        (refusing(1), refusing(2), refusing(3)),
        (true, false, false)
    );
    g.used(3, Signal::Spans, Count::new(10, 1), NOON);
    assert!(refusing(3));
    g.set_span_default(None);
    assert_eq!(
        (refusing(1), refusing(2), refusing(3)),
        (false, false, true)
    );
}

#[test]
fn spans_count_spans_not_bytes() {
    let g = Gate::default();
    g.set_span_default(Some(3));
    g.used(1, Signal::Spans, Count::new(2, 1_000_000_000), NOON);
    assert_eq!(g.limits(1, NOON).quota, [false, false, false, false]);
}

#[test]
fn the_default_span_spike_rate_takes_a_burst_of_50000() {
    let g = Gate::default();
    g.set_span_default(None);
    g.used(1, Signal::Spans, Count::new(49_999, 1), NOON);
    assert_eq!(g.limits(1, NOON).spike, [None, None, None, None]);
    g.used(1, Signal::Spans, Count::new(1, 1), NOON);
    let l = g.limits(1, NOON);
    assert_eq!(l.spike, [None, None, Some(1), None]);
    assert_eq!(l.reason(Signal::Spans), "davy_spike");
    let off = Settings {
        spike_spans: Spike::Off,
        ..Settings::default()
    };
    g.load(HashMap::from([(2, off)]), NOON);
    g.used(2, Signal::Spans, Count::new(1_000_000, 1), NOON);
    assert_eq!(g.limits(2, NOON).spike, [None, None, None, None]);
}

#[test]
fn span_settings_are_stored_and_read_back() {
    let mut c = Connection::open_in_memory().unwrap();
    store::init(&mut c).unwrap();
    store::create_project(&c, "a").unwrap();
    store::create_project(&c, "b").unwrap();
    let s = Settings {
        spans: SpanQuota::Count(1_000),
        spike_spans: Spike::Rate(50),
        ..Settings::default()
    };
    settings::store(&c, 1, &s).unwrap();
    settings::store(&c, 2, &spans(SpanQuota::Off)).unwrap();
    let columns: Vec<(Option<i64>, Option<i64>)> = c
        .prepare("SELECT quota_spans, spike_spans FROM projects ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(columns, [(Some(1_000), Some(50)), (Some(0), None)]);
    assert_eq!(
        settings::all(&c).unwrap(),
        HashMap::from([(1, s), (2, spans(SpanQuota::Off))])
    );
    assert_eq!(
        (
            s.cap(
                2,
                Defaults {
                    spans: Some(7),
                    ..Defaults::default()
                }
            ),
            s.rate(2)
        ),
        (Some(1_000), Some(50))
    );
    let defaults = Settings::default();
    assert_eq!(
        (
            defaults.cap(
                2,
                Defaults {
                    spans: Some(7),
                    ..Defaults::default()
                }
            ),
            defaults.cap(
                2,
                Defaults {
                    spans: None,
                    ..Defaults::default()
                }
            ),
            defaults.rate(2)
        ),
        (Some(7), None, Some(5_000))
    );
    assert_eq!(
        spans(SpanQuota::Off).cap(
            2,
            Defaults {
                spans: Some(7),
                ..Defaults::default()
            }
        ),
        None
    );
}

#[test]
fn the_cli_reads_span_quotas() {
    assert_eq!(cli::span_quota("5000"), Ok(SpanQuota::Count(5000)));
    assert_eq!(cli::span_quota("off"), Ok(SpanQuota::Off));
    assert_eq!(cli::span_quota("default"), Ok(SpanQuota::Default));
    for bad in ["0", "-5", "1.5", "lots", ""] {
        assert!(cli::span_quota(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn the_status_shows_spans_sent_today_and_counts_a_refused_transaction_once() {
    let mut c = Connection::open_in_memory().unwrap();
    store::init(&mut c).unwrap();
    store::create_project(&c, "a").unwrap();
    store::create_project(&c, "b").unwrap();
    let row = Row {
        day: date(2026, 11, 26),
        project: 1,
        signal: Signal::Spans,
        count: Count::new(1_000_000, 190_000_000),
    };
    crate::usage::write(&c, &[row]).unwrap();
    client_report::add_own(&c, 1, DAY_MS, QUOTA, "transaction", 1).unwrap();
    client_report::add_own(&c, 1, DAY_MS, QUOTA, "span", 4).unwrap();
    let all = status::all(&c, NOON).unwrap();
    assert!(!all.contains_key(&2), "a project with no spans shows none");
    let s = all[&1];
    assert_eq!(s.refused, [[0, 0, 4, 0], [0, 0, 0, 0]]);
    let json = s.json(NOON);
    assert_eq!(
        (
            &json["refused_today"],
            &json["refused_spans_today"],
            &json["traces_off_refused_today"]
        ),
        (
            &serde_json::json!({"davy_quota": 0, "davy_spike": 0}),
            &serde_json::json!({"davy_quota": 4, "davy_spike": 0}),
            &serde_json::json!({"spans": 0, "requests": 0}),
        )
    );
    assert_eq!(
        json["spans"],
        serde_json::json!({
            "quota": 5_000_000, "today": 1_000_000, "percent": 20,
            "refusing": false, "setting": "default",
        })
    );
    assert_eq!(
        json["spike"]["spans"],
        serde_json::json!({"setting": "default", "per_second": 5000})
    );
    let text = s.text(NOON);
    assert!(
        text.contains("\nspans: 1000000 of 5000000 today (20%)\n"),
        "{text}"
    );
    assert!(
        text.contains("\nspike spans: 5000 a second, the default\n"),
        "{text}"
    );
    assert!(
        text.contains(
            "\nrefused today past a quota: 0 error events, 0 log records, 4 spans, 0 requests\n"
        ),
        "{text}"
    );
    let quiet = status::Status::default();
    assert_eq!(quiet.json(NOON).get("spans"), None);
    assert!(!quiet.text(NOON).contains("spans"));
}

/// A store with project 1 and `spans` of them stored today.
fn stored_spans(spans: usize) -> Connection {
    let mut c = Connection::open_in_memory().unwrap();
    store::init(&mut c).unwrap();
    store::create_project(&c, "a").unwrap();
    let row = Row {
        day: date(2026, 11, 26),
        project: 1,
        signal: Signal::Spans,
        count: Count::new(spans, spans * 190),
    };
    crate::usage::write(&c, &[row]).unwrap();
    c
}

/// [`stored_spans`] with `quota` the default span quota `davy serve`
/// recorded.
fn recorded(spans: usize, quota: Option<u64>) -> Connection {
    let c = stored_spans(spans);
    settings::record_span_default(&c, quota).unwrap();
    c
}

#[test]
fn the_status_reads_the_default_span_quota_the_server_recorded() {
    let lowered = status::all(&recorded(4, Some(3)), NOON).unwrap()[&1];
    assert_eq!(
        lowered.json(NOON)["spans"],
        serde_json::json!({
            "quota": 3, "today": 4, "percent": 133,
            "refusing": true, "setting": "default",
        })
    );
    let text = lowered.text(NOON);
    assert!(
        text.contains("\nspans: 4 of 3 today (133%), refusing\n"),
        "{text}"
    );
    let c = recorded(6_000_000, Some(10_000_000));
    let raised = status::of(&c, 1, NOON).unwrap();
    assert_eq!(
        raised.json(NOON)["spans"],
        serde_json::json!({
            "quota": 10_000_000, "today": 6_000_000, "percent": 60,
            "refusing": false, "setting": "default",
        })
    );
    let off = status::all(&recorded(6_000_000, None), NOON).unwrap()[&1];
    assert_eq!(off.json(NOON)["spans"], serde_json::Value::Null);
    assert!(off.text(NOON).contains("\nspans: no quota\n"));
    let unrecorded = status::all(&stored_spans(6_000_000), NOON).unwrap()[&1];
    assert_eq!(unrecorded.json(NOON)["spans"]["quota"], 5_000_000);
    // A later server records its own default over the last one.
    settings::record_span_default(&c, Some(5)).unwrap();
    assert_eq!(settings::span_default(&c).unwrap(), Some(5));
}

#[test]
fn only_the_gate_says_whether_spans_are_refused_now() {
    let stored = status::all(&recorded(4, Some(3)), NOON).unwrap()[&1];
    let mut json = stored.json(NOON);
    assert_eq!(json["spans"]["refusing"], true);
    // A server that refuses at another default than the recorded one.
    status::live(&mut json, &Gate::default().limits(1, NOON));
    assert_eq!(json["spans"]["refusing"], false);
    let g = Gate::default();
    g.set_span_default(Some(2));
    g.used(1, Signal::Spans, Count::new(2, 1), NOON);
    let quiet = recorded(1, Some(3));
    let mut json = status::of(&quiet, 1, NOON).unwrap().json(NOON);
    assert_eq!(json["spans"]["refusing"], false);
    status::live(&mut json, &g.limits(1, NOON));
    assert_eq!(json["spans"]["refusing"], true);
}

#[test]
fn the_status_shows_what_a_project_with_traces_off_refused_today() {
    let mut c = Connection::open_in_memory().unwrap();
    store::init(&mut c).unwrap();
    store::create_project(&c, "a").unwrap();
    c.execute("UPDATE projects SET traces_keep=0 WHERE id=1", [])
        .unwrap();
    let s = status::of(&c, 1, NOON).unwrap();
    assert!(s.traces_off());
    assert_eq!(
        s.json(NOON)["traces_off_refused_today"],
        serde_json::json!({"spans": 0, "requests": 0}),
        "a keep rate shows spans before anything is refused"
    );
    client_report::add_own(&c, 1, DAY_MS, TRACES_OFF, "transaction", 1).unwrap();
    client_report::add_own(&c, 1, DAY_MS, TRACES_OFF, "span", 5).unwrap();
    let requests = vec![Requests {
        day: date(2026, 11, 26),
        project: 1,
        reason: TRACES_OFF,
        quantity: 2,
    }];
    write(
        &c,
        &Flush {
            requests,
            ..Flush::default()
        },
    )
    .unwrap();
    let s = status::of(&c, 1, NOON).unwrap();
    assert_eq!((s.traces_off, s.refused), ([5, 2], [[0; 4]; 2]));
    assert_eq!(
        s.json(NOON)["traces_off_refused_today"],
        serde_json::json!({"spans": 5, "requests": 2})
    );
    let text = s.text(NOON);
    assert!(
        text.contains("\nrefused today with traces off: 5 spans, 2 requests\n"),
        "{text}"
    );
}
