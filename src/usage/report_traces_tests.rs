//! Trace days in the report: shown, with the trace part of the forecast,
//! only on a server with `--unstable-traces`.

use super::*;
use crate::{
    logs::store::log_days,
    store,
    usage::{Count, stored},
};

const MB: u64 = 1_000_000;
const GB: u64 = 1_000 * MB;

fn day(s: &str) -> Date {
    s.parse().unwrap()
}

fn at(s: &str) -> i64 {
    time::nanos(s.parse().unwrap()).unwrap()
}

/// shop keeps spans 14 days, received errors, received 900,000 spans of
/// 500 MB on 2026-11-23 and stored 1,000,000 spans of 400 MB of weight on
/// each of the 7 days before 2026-11-24, 150 MB on disk each. With
/// `traces` the server runs with `--unstable-traces`.
fn report(traces: bool) -> Report {
    let mut c = Connection::open_in_memory().unwrap();
    store::init(&mut c).unwrap();
    store::create_project(&c, "shop").unwrap();
    c.execute(
        "UPDATE projects SET trace_retention_days=14, created_at=?1 WHERE slug='shop'",
        [at("2026-11-01T00:00:00Z") / 1_000_000],
    )
    .unwrap();
    c.execute_batch(
        "INSERT INTO usage_daily(day, project_id, signal, records, bytes) VALUES
         ('2026-11-22', 1, 'errors', 1000, 3000000),
         ('2026-11-23', 1, 'errors', 1000, 3000000),
         ('2026-11-23', 1, 'spans', 900000, 500000000);
         INSERT INTO issues(id,project_id,grouping_version,fingerprint,title,level,status,first_seen,last_seen,event_count) VALUES
         (1,1,1,'a','A','error','unresolved',0,0,2000);",
    )
    .unwrap();
    let days: Vec<Date> = (17..=23).map(|d| day(&format!("2026-11-{d}"))).collect();
    let rows = days
        .iter()
        .map(|d| log_days::Row {
            day: *d,
            project: 1,
            count: Count {
                records: 1_000_000,
                bytes: 400 * MB,
            },
        })
        .collect();
    let flush = log_days::Flush {
        start: None,
        drops: Vec::new(),
        segments: vec![log_days::Segment {
            rows,
            marks: Vec::new(),
        }],
    };
    stored::write_traces(&c, &flush).unwrap();
    let req = Request {
        project: None,
        since: Some("1d".into()),
        what_if: WhatIf::default(),
        defaults: retention::Defaults {
            traces: traces.then(|| retention::Days::new(30).unwrap()),
            ..retention::Defaults::default()
        },
    };
    let disk = Disk {
        trace_closed: days.iter().map(|d| (*d, 150 * MB)).collect(),
        sqlite: GB,
        total: 500 * GB,
        free: 100 * GB,
        ..Disk::default()
    };
    prepare(&c, &req, at("2026-11-24T12:00:00Z"))
        .unwrap()
        .finish(Ok(disk))
}

#[test]
fn a_server_that_takes_spans_shows_its_trace_days_and_what_spans_add() {
    let r = report(true);
    let v = r.json(false);
    assert_eq!(
        (&v["davy"]["traces_hot"], &v["davy"]["traces_cold"]),
        (&json!(1_050_000_000), &json!(0))
    );
    assert_eq!(
        v["basis"]["traces"],
        json!({
            "spans_per_day": 1_000_000,
            "bytes_per_span": 150,
            "own_days": 7,
            "basis": "measured",
            "growth_per_day": 150_000_000,
            "longest_trace_days": 14,
            // Today and 7 hot days at 150 MB, 7 cold days at 36 MB.
            "steady_state": 1_452_000_000_u64,
        })
    );
}

#[test]
fn a_server_without_the_flag_names_no_trace_day_and_counts_them_fixed() {
    let r = report(false);
    let v = r.json(false);
    assert_eq!(v["davy"].get("traces_hot"), None);
    assert_eq!(v["davy"].get("traces_cold"), None);
    assert_eq!(v["basis"].get("traces"), None);
    let f = r.forecast.as_ref().unwrap();
    assert_eq!(f.traces, None);
    // The 1.05 GB of trace days stay as they are; with the flag they grow
    // to 8 days of 150 MB hot and 7 of 36 MB cold, 1.452 GB.
    let with = report(true).forecast.unwrap().steady_state;
    assert_eq!(with - f.steady_state, 402 * MB);
    // They are other files, as before trace days were named.
    assert_eq!(v["davy"]["other"], json!(1_050_000_000));
}

/// The lines of `r` for a terminal that start with `label`.
fn lines(r: &Report, label: &str) -> Vec<String> {
    let mut out = Vec::new();
    r.text(&mut out).unwrap();
    String::from_utf8(out)
        .unwrap()
        .lines()
        .filter(|l| l.starts_with(label))
        .map(str::to_owned)
        .collect()
}

#[test]
fn a_terminal_shows_trace_days_and_their_basis_only_with_the_flag() {
    assert_eq!(
        lines(&report(true), "davy "),
        ["davy      logs 0 B (today 0 B), traces 1.1 GB, sqlite 1.0 GB, uploads 0 B, other 0 B"]
    );
    assert_eq!(
        lines(&report(true), "traces "),
        [
            "traces    1000000 spans a day at 150 B each, measured: bytes per span measured on 7 of 7 days here; 150.0 MB a day until 14 days of spans and today take 1.5 GB"
        ]
    );
    assert_eq!(
        lines(&report(false), "davy "),
        ["davy      logs 0 B (today 0 B), sqlite 1.0 GB, uploads 0 B, other 1.1 GB"]
    );
    assert_eq!(lines(&report(false), "traces "), Vec::<String>::new());
}

#[test]
fn a_server_that_takes_spans_counts_them_per_project_as_logs() {
    let v = report(true).json(false);
    let shop = &v["projects"][0];
    // The window is 1.5 days, from 2026-11-23 to 12:00 the day after.
    assert_eq!(
        shop["signals"]["spans"],
        json!({
            "records": 900_000,
            "bytes": 500_000_000,
            "records_per_day": 600_000.0,
            "bytes_per_day": 333_333_333,
        })
    );
    assert_eq!(
        shop["spans_stored"],
        json!({
            "records": 1_000_000,
            "bytes": 400_000_000,
            "records_per_day": 666_666.7,
            "bytes_per_day": 266_666_667,
        })
    );
    assert_eq!(shop["traces_days"], json!(14));
}

#[test]
fn a_server_without_the_flag_names_no_span_count() {
    let v = report(false).json(false);
    let shop = &v["projects"][0];
    let signals: Vec<&str> = shop["signals"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        signals,
        ["checkins", "errors", "feedback", "logs", "sessions"]
    );
    assert_eq!(shop.get("spans_stored"), None);
    assert_eq!(shop.get("traces_days"), None);
}

#[test]
fn a_terminal_lists_span_rows_only_with_the_flag() {
    let (spans, keeps) = ("shop                 spans", "shop                 keeps");
    assert_eq!(
        lines(&report(true), spans),
        [
            "shop                 spans             900000   500.0 MB       600000   333.3 MB",
            "shop                 spans_stored     1000000   400.0 MB     666666.7   266.7 MB",
        ]
    );
    assert_eq!(
        lines(&report(true), keeps),
        ["shop                 keeps logs 30 days, errors 36500 days, traces 14 days"]
    );
    assert_eq!(lines(&report(false), spans), Vec::<String>::new());
    assert_eq!(
        lines(&report(false), keeps),
        ["shop                 keeps logs 30 days, errors 36500 days"]
    );
}

/// shop has an error quota of 100 and, from a run with the flag, a span
/// quota of 5,000, a span spike rate of 50/s and a keep rate of 0.5.
/// Today it stored 10 events and 1,200 spans, and 30 spans were refused
/// over the quota and 4 with its traces off.
fn limited(traces: bool) -> Report {
    let mut c = Connection::open_in_memory().unwrap();
    store::init(&mut c).unwrap();
    store::create_project(&c, "shop").unwrap();
    c.execute_batch(
        "UPDATE projects SET quota_errors=100, quota_spans=5000, spike_spans=50, traces_keep=0.5;
         INSERT INTO usage_daily(day, project_id, signal, records, bytes) VALUES
         ('2026-11-24', 1, 'errors', 10, 30000),
         ('2026-11-24', 1, 'spans', 1200, 600000);",
    )
    .unwrap();
    for (reason, n) in [("davy_quota", 30), ("davy_traces_off", 4)] {
        c.execute(
            "INSERT INTO client_reports(day, project_id, reason, category, quantity) VALUES (?1, 1, ?2, 'span', ?3)",
            (at("2026-11-24T00:00:00Z") / 1_000_000, reason, n),
        )
        .unwrap();
    }
    let req = Request {
        project: None,
        since: Some("1d".into()),
        what_if: WhatIf::default(),
        defaults: retention::Defaults {
            traces: traces.then(|| retention::Days::new(30).unwrap()),
            ..retention::Defaults::default()
        },
    };
    prepare(&c, &req, at("2026-11-24T12:00:00Z"))
        .unwrap()
        .finish(Ok(Disk::default()))
}

#[test]
fn limits_name_spans_only_with_the_flag() {
    let with = limited(true).json(false);
    let limits = &with["projects"][0]["limits"];
    assert_eq!(
        limits["spans"],
        json!({"percent": 24, "quota": 5000, "refusing": false, "setting": "set", "today": 1200})
    );
    assert_eq!(
        limits["spike"]["spans"],
        json!({"per_second": 50, "setting": "set"})
    );
    assert_eq!(
        limits["refused_spans_today"],
        json!({"davy_quota": 30, "davy_spike": 0})
    );
    assert_eq!(
        limits["traces_off_refused_today"],
        json!({"requests": 0, "spans": 4})
    );
    let without = limited(false).json(false);
    assert_eq!(
        without["projects"][0]["limits"],
        json!({
            "busy_refused_requests_today": 0,
            "errors": {"percent": 10, "quota": 100, "refusing": false, "today": 10},
            "logs": null,
            "refused_log_requests_today": {"davy_quota": 0, "davy_spike": 0},
            "refused_today": {"davy_quota": 0, "davy_spike": 0},
            "resets_at": "2026-11-25T00:00:00Z",
            "spike": {
                "errors": {"per_second": 4000, "setting": "default"},
                "logs": {"per_second": null, "setting": "off"},
            },
            "warn_percent": 80,
        })
    );
    let shop = "shop                 errors 10 of";
    assert_eq!(
        lines(&limited(true), shop),
        [concat!(
            "shop                 errors 10 of 100 today (10%), spans 1200 of 5000 today (24%), ",
            "spike errors 4000/s (default), logs off, spans 50/s, refused today 0 over quota, ",
            "0 over spike, spans 30 over quota, 0 over spike, traces off refused 4 spans, 0 requests"
        )]
    );
    assert_eq!(
        lines(&limited(false), shop),
        [concat!(
            "shop                 errors 10 of 100 today (10%), spike errors 4000/s (default), ",
            "logs off, refused today 0 over quota, 0 over spike"
        )]
    );
}
