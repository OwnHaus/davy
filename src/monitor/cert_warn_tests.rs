//! `monitor.expiring` for certificates as checks store them: each stage
//! once per certificate, whatever host served it, the rows of a monitor
//! deleted when its URL, project or existence changes, and nothing from a
//! check of a URL an edit replaced.

use super::cert::{Certificate, Served, Validity};
use super::check::Checked;
use super::checkin_store_tests::{memory, ms};
use super::edit::{Edit, edit};
use super::http::HttpTarget;
use super::{CheckUrl, Expect, NewMonitor, Outcome, Target, store};
use crate::alert::Destination;
use rusqlite::Connection;
use std::time::Duration;

const URL: &str = "https://api.example.com/";
/// 90 days, warned from 2026-12-16 and again from 2026-12-29.
const OLD: (&str, &str) = ("2026-10-01T00:00:00Z", DEC_30);
/// The `notAfter` of [`OLD`].
const DEC_30: &str = "2026-12-30T00:00:00Z";
/// 90 days, warned from 2026-12-22, six days after [`OLD`].
const LATER: (&str, &str) = ("2026-10-07T00:00:00Z", JAN_5);
/// The `notAfter` of [`LATER`].
const JAN_5: &str = "2027-01-05T00:00:00Z";

fn http(url: &str) -> Target {
    Target::Http(HttpTarget::get(
        CheckUrl::parse(url).unwrap(),
        Expect::Status,
        Duration::from_secs(30),
    ))
}

/// Project 1 with a Slack channel and the HTTP monitor `API` of `url`,
/// which warns `tls` ahead.
fn monitor(url: &str, tls: Option<Duration>) -> (Connection, i64) {
    let c = memory();
    let slack = Destination::Slack(CheckUrl::parse("https://hooks.example/x").unwrap());
    crate::alert::store::add(&c, Some(1), &slack, false, 0).unwrap();
    let m = NewMonitor::new("API", http(url), None)
        .unwrap()
        .with_tls_expiry(tls)
        .unwrap();
    let id = store::add(&c, 1, &m, 0).unwrap().id;
    (c, id)
}

/// The default monitor of [`URL`], warning 14 days ahead.
fn api() -> (Connection, i64) {
    monitor(URL, Some(Duration::from_hours(14 * 24)))
}

/// An answer from `url` over the certificate `host` served with `dates`.
fn answer(url: &str, host: &str, dates: (&str, &str)) -> Checked {
    Checked {
        outcome: Outcome::Up,
        status: Some(200),
        ms: 50,
        certificate: Certificate::Read(Served {
            host: host.into(),
            validity: Validity {
                not_before: ms(dates.0),
                not_after: ms(dates.1),
            },
        }),
        url: Some(url.into()),
    }
}

/// Stores a check of [`URL`] at `at`, judged for warnings.
fn check(c: &Connection, id: i64, dates: (&str, &str), at: &str) {
    let got = answer(URL, "api.example.com:443", dates);
    assert!(store::checked(c, id, ms(at), &got, true).unwrap());
}

/// The Slack lines of `monitor.expiring` queued so far.
fn sent(c: &Connection) -> Vec<String> {
    c.prepare("SELECT payload FROM notifications WHERE type='monitor.expiring' ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(|p| {
            let body: serde_json::Value = serde_json::from_str(&p.unwrap()).unwrap();
            body["text"].as_str().unwrap().to_owned()
        })
        .collect()
}

/// A warning row: project, what, subject, stage and the earliest and the
/// latest `notAfter` warned about.
type Row = (i64, String, String, i64, i64, i64);

/// Every warning row.
fn rows(c: &Connection) -> Vec<Row> {
    c.prepare(
        "SELECT project_id,what,subject,stage,not_after_low,not_after_high FROM expiry_warnings
         ORDER BY 1,2,3,4",
    )
    .unwrap()
    .query_map([], |r| {
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get(3)?,
            r.get(4)?,
            r.get(5)?,
        ))
    })
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

/// The row of one certificate of `monitor`, valid until `not_after`.
fn row(project: i64, monitor: &str, stage: i64, not_after: &str) -> Row {
    span(project, monitor, stage, (not_after, not_after))
}

/// The row of `monitor` whose warnings span `not_after`.
fn span(project: i64, monitor: &str, stage: i64, not_after: (&str, &str)) -> Row {
    (
        project,
        "certificate".into(),
        monitor.into(),
        stage,
        ms(not_after.0),
        ms(not_after.1),
    )
}

#[test]
fn each_stage_of_a_90_day_certificate_sends_one_notice() {
    let (c, id) = api();
    check(&c, id, OLD, "2026-12-15T23:59:59Z");
    assert_eq!(sent(&c), [] as [&str; 0]);
    check(&c, id, OLD, "2026-12-16T00:00:00Z");
    check(&c, id, OLD, "2026-12-20T00:00:00Z");
    check(&c, id, OLD, "2026-12-29T00:00:00Z");
    assert_eq!(
        sent(&c),
        ["[shop] API: certificate for api.example.com expires in 14 days (2026-12-30)"]
    );
    check(&c, id, OLD, "2026-12-29T00:00:01Z");
    check(&c, id, OLD, "2026-12-29T12:00:00Z");
    check(&c, id, OLD, "2026-12-30T06:00:00Z");
    assert_eq!(
        sent(&c),
        [
            "[shop] API: certificate for api.example.com expires in 14 days (2026-12-30)",
            "[shop] API: certificate for api.example.com expires within a day (2026-12-30)",
        ]
    );
    assert_eq!(rows(&c), [row(1, "1", 1, DEC_30), row(1, "1", 2, DEC_30)]);
}

#[test]
fn a_6_day_certificate_warns_36_hours_ahead() {
    let (c, id) = api();
    let short = ("2026-12-01T00:00:00Z", "2026-12-07T00:00:00Z");
    check(&c, id, short, "2026-12-05T11:59:59Z");
    assert_eq!(sent(&c), [] as [&str; 0]);
    check(&c, id, short, "2026-12-05T12:00:00Z");
    assert_eq!(
        sent(&c),
        ["[shop] API: certificate for api.example.com expires in 1 day (2026-12-07)"]
    );
}

#[test]
fn a_renewal_warns_no_more() {
    let (c, id) = api();
    check(&c, id, OLD, "2026-12-16T00:00:00Z");
    let renewed = ("2026-12-16T00:00:00Z", "2027-03-16T00:00:00Z");
    check(&c, id, renewed, "2026-12-17T00:00:00Z");
    check(&c, id, renewed, "2026-12-29T12:00:00Z");
    check(&c, id, renewed, "2027-01-15T00:00:00Z");
    assert_eq!(
        sent(&c),
        ["[shop] API: certificate for api.example.com expires in 14 days (2026-12-30)"]
    );
}

#[test]
fn a_redirect_to_a_new_host_at_every_check_sends_one_notice() {
    let (c, id) = api();
    for (n, at) in [
        "2026-12-20T00:00:00Z",
        "2026-12-20T00:01:00Z",
        "2026-12-20T00:02:00Z",
    ]
    .iter()
    .enumerate()
    {
        let got = answer(URL, &format!("edge-{n}.example.net:443"), OLD);
        assert!(store::checked(&c, id, ms(at), &got, true).unwrap());
    }
    assert_eq!(
        sent(&c),
        ["[shop] API: certificate for api.example.com expires in 10 days (2026-12-30)"]
    );
    let host: String = c
        .query_row("SELECT tls_host FROM monitors WHERE id=?1", [id], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(host, "edge-2.example.net:443");
}

#[test]
fn an_http_url_names_its_host_without_the_port() {
    let url = "http://api.example.com:8080/health";
    let (c, id) = monitor(url, Some(Duration::from_hours(14 * 24)));
    let got = answer(url, "api.example.com:443", OLD);
    assert!(store::checked(&c, id, ms("2026-12-20T00:00:00Z"), &got, true).unwrap());
    assert_eq!(
        sent(&c),
        ["[shop] API: certificate for api.example.com expires in 10 days (2026-12-30)"]
    );
}

#[test]
fn two_certificates_that_alternate_send_one_notice_each() {
    let (c, id) = api();
    for (dates, at) in [
        (OLD, "2026-12-23T00:00:00Z"),
        (LATER, "2026-12-23T00:01:00Z"),
        (OLD, "2026-12-23T00:02:00Z"),
        (LATER, "2026-12-23T00:03:00Z"),
        (OLD, "2026-12-23T00:04:00Z"),
    ] {
        check(&c, id, dates, at);
    }
    assert_eq!(
        sent(&c),
        [
            "[shop] API: certificate for api.example.com expires in 7 days (2026-12-30)",
            "[shop] API: certificate for api.example.com expires in 12 days (2027-01-05)",
        ]
    );
}

#[test]
fn the_earlier_of_two_certificates_seen_second_warns_at_each_stage() {
    let (c, id) = api();
    for (dates, at) in [
        (LATER, "2026-12-23T00:00:00Z"),
        (OLD, "2026-12-23T00:01:00Z"),
        (LATER, "2026-12-23T00:02:00Z"),
        (OLD, "2026-12-23T00:03:00Z"),
        (OLD, "2026-12-29T06:00:00Z"),
        (LATER, "2026-12-29T06:01:00Z"),
        (LATER, "2027-01-04T06:00:00Z"),
        (OLD, "2027-01-04T06:01:00Z"),
    ] {
        check(&c, id, dates, at);
    }
    assert_eq!(
        sent(&c),
        [
            "[shop] API: certificate for api.example.com expires in 13 days (2027-01-05)",
            "[shop] API: certificate for api.example.com expires in 6 days (2026-12-30)",
            "[shop] API: certificate for api.example.com expires within a day (2026-12-30)",
            "[shop] API: certificate for api.example.com expires within a day (2027-01-05)",
        ]
    );
    assert_eq!(
        rows(&c),
        [
            span(1, "1", 1, (DEC_30, JAN_5)),
            span(1, "1", 2, (DEC_30, JAN_5))
        ]
    );
}

#[test]
fn a_rollback_to_a_warned_certificate_sends_nothing() {
    let (c, id) = api();
    check(&c, id, OLD, "2026-12-20T00:00:00Z");
    let renewed = ("2026-12-20T00:00:00Z", "2027-03-20T00:00:00Z");
    check(&c, id, renewed, "2026-12-21T00:00:00Z");
    check(&c, id, OLD, "2026-12-22T00:00:00Z");
    check(&c, id, renewed, "2026-12-23T00:00:00Z");
    check(&c, id, OLD, "2026-12-24T00:00:00Z");
    assert_eq!(
        sent(&c),
        ["[shop] API: certificate for api.example.com expires in 10 days (2026-12-30)"]
    );
    assert_eq!(rows(&c), [row(1, "1", 1, DEC_30)]);
}

#[test]
fn a_certificate_already_past_its_point_at_the_upgrade_sends_one() {
    let (c, id) = api();
    let got = answer(URL, "api.example.com:443", OLD);
    assert!(store::checked(&c, id, ms("2026-12-20T00:00:00Z"), &got, false).unwrap());
    assert_eq!((sent(&c), rows(&c)), (vec![], vec![]));
    check(&c, id, OLD, "2026-12-29T06:00:00Z");
    check(&c, id, OLD, "2026-12-29T06:01:00Z");
    assert_eq!(
        sent(&c),
        ["[shop] API: certificate for api.example.com expires within a day (2026-12-30)"]
    );
    assert_eq!(rows(&c), [row(1, "1", 1, DEC_30), row(1, "1", 2, DEC_30)]);
}

#[test]
fn nothing_goes_without_the_flag_or_with_the_warning_off() {
    let (c, id) = api();
    let got = answer(URL, "api.example.com:443", OLD);
    assert!(store::checked(&c, id, ms("2026-12-29T06:00:00Z"), &got, false).unwrap());
    let (off, quiet) = monitor(URL, None);
    check(&off, quiet, OLD, "2026-12-29T06:00:00Z");
    assert_eq!(
        (sent(&c), rows(&c), sent(&off), rows(&off)),
        (vec![], vec![], vec![], vec![])
    );
}

#[test]
fn the_rows_of_a_monitor_go_on_a_url_edit_a_move_and_its_removal() {
    let (c, id) = api();
    crate::store::create_project(&c, "blog").unwrap();
    let slack = Destination::Slack(CheckUrl::parse("https://hooks.example/blog").unwrap());
    crate::alert::store::add(&c, Some(2), &slack, false, 0).unwrap();
    let other = api_second(&c);
    check(&c, id, OLD, "2026-12-20T00:00:00Z");
    check(&c, other, OLD, "2026-12-20T00:00:00Z");
    let both = [row(1, "1", 1, DEC_30), row(1, "2", 1, DEC_30)];
    assert_eq!(rows(&c), both);
    let renamed = Edit {
        name: Some("Shop API".into()),
        ..Edit::default()
    };
    edit(&c, id, &renamed, 1).unwrap();
    assert_eq!(rows(&c), both);
    let v2 = "https://api.example.com/v2";
    let moved_url = Edit {
        url: Some(CheckUrl::parse(v2).unwrap()),
        ..Edit::default()
    };
    edit(&c, id, &moved_url, 2).unwrap();
    assert_eq!(rows(&c), [row(1, "2", 1, DEC_30)]);
    let got = answer(v2, "api.example.com:443", OLD);
    assert!(store::checked(&c, id, ms("2026-12-20T00:05:00Z"), &got, true).unwrap());
    assert_eq!(rows(&c), both);
    let moved = Edit {
        project: Some(2),
        ..Edit::default()
    };
    edit(&c, id, &moved, 3).unwrap();
    assert_eq!(rows(&c), [row(1, "2", 1, DEC_30)]);
    assert!(store::checked(&c, id, ms("2026-12-20T00:10:00Z"), &got, true).unwrap());
    assert_eq!(rows(&c), [row(1, "2", 1, DEC_30), row(2, "1", 1, DEC_30)]);
    assert_eq!(
        sent(&c),
        [
            "[shop] API: certificate for api.example.com expires in 10 days (2026-12-30)",
            "[shop] Mirror: certificate for api.example.com expires in 10 days (2026-12-30)",
            "[shop] Shop API: certificate for api.example.com expires in 9 days (2026-12-30)",
            "[blog] Shop API: certificate for api.example.com expires in 9 days (2026-12-30)",
        ]
    );
    assert!(store::remove(&c, other).unwrap());
    assert_eq!(rows(&c), [row(2, "1", 1, DEC_30)]);
    assert!(store::remove(&c, id).unwrap());
    assert_eq!(rows(&c), []);
}

/// A second monitor of [`URL`] in project 1.
fn api_second(c: &Connection) -> i64 {
    let m = NewMonitor::new("Mirror", http(URL), None).unwrap();
    store::add(c, 1, &m, 0).unwrap().id
}

#[test]
fn a_check_of_the_url_an_edit_replaced_writes_and_warns_nothing() {
    let (c, id) = api();
    let to = Edit {
        url: Some(CheckUrl::parse("https://new.example.com/").unwrap()),
        ..Edit::default()
    };
    edit(&c, id, &to, 1).unwrap();
    let late = answer(URL, "api.example.com:443", OLD);
    assert!(store::checked(&c, id, ms("2026-12-29T06:00:00Z"), &late, true).unwrap());
    let stored: (Option<String>, Option<i64>) = c
        .query_row(
            "SELECT tls_host,tls_not_after FROM monitors WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((stored, sent(&c), rows(&c)), ((None, None), vec![], vec![]));
}

#[test]
fn the_sweep_deletes_a_row_30_days_after_its_not_after() {
    let (c, id) = api();
    check(&c, id, OLD, "2026-12-20T00:00:00Z");
    store::sweep(&c, ms("2027-01-29T00:00:00Z")).unwrap();
    assert_eq!(rows(&c), [row(1, "1", 1, DEC_30)]);
    store::sweep(&c, ms("2027-01-29T00:00:00.001Z")).unwrap();
    assert_eq!(rows(&c), []);
}

#[test]
fn the_queued_webhook_body_is_fixed() {
    let (c, id) = api();
    let hook = Destination::Webhook(CheckUrl::parse("https://hooks.example/y").unwrap());
    crate::alert::store::add(&c, Some(1), &hook, false, 0).unwrap();
    check(&c, id, OLD, "2026-12-16T09:30:00Z");
    let body: String = c
        .query_row(
            "SELECT payload FROM notifications WHERE type='monitor.expiring' AND channel_id=2",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        body,
        r#"{"id":2,"type":"monitor.expiring","project":"shop","at":"2026-12-16T09:30:00Z","monitor":{"id":1,"name":"API"},"expiring":{"what":"certificate","name":"api.example.com:443","expires_at":"2026-12-30T00:00:00Z","days_left":13}}"#
    );
}

#[test]
fn a_certificate_served_long_after_it_expired_warns_once() {
    let (c, id) = api();
    check(&c, id, OLD, "2027-01-02T00:00:00Z");
    for day in 1..=5 {
        let at = format!("2027-03-0{day}T00:00:00Z");
        check(&c, id, OLD, &at);
        store::sweep(&c, ms(&at)).unwrap();
    }
    assert_eq!(
        sent(&c),
        ["[shop] API: certificate for api.example.com expired 3 days ago (2026-12-30)"]
    );
    assert_eq!(rows(&c), []);
}

#[test]
fn a_certificate_warns_until_30_days_after_its_not_after() {
    let (c, id) = api();
    check(&c, id, OLD, "2027-01-29T00:00:00Z");
    assert_eq!((sent(&c), rows(&c)), (vec![], vec![]));
    let (c, id) = api();
    check(&c, id, OLD, "2027-01-28T23:59:59.999Z");
    assert_eq!(
        sent(&c),
        ["[shop] API: certificate for api.example.com expired 29 days ago (2026-12-30)"]
    );
}
