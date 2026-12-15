//! What the writer stores of the RDAP task's results: the cadence and the
//! backoff of each domain, the start of a run of failures, the bootstrap's
//! pairs, the domain warnings once per project and stage, and the sweep
//! of domains no monitor names.

use super::checkin_store_tests::{memory, ms};
use super::expiry::Registration;
use super::name::DomainName;
use super::rdap::Failure;
use super::rdap_store::{self, DAY_MS, Write, apply};
use super::{CheckUrl, Expect, NewMonitor, Target, http::HttpTarget, store};
use crate::alert::Destination;
use crate::event::Timestamp;
use rusqlite::Connection;
use std::time::Duration;

const HOUR_MS: Timestamp = 3600 * 1000;
/// The registration of `example.com` ends here, so a 30-day warning
/// starts on 2026-12-11.
pub(super) const ENDS: &str = "2027-01-10T00:00:00Z";

/// A monitor named `name` of `project` that names `domain` and warns
/// `days` ahead.
fn monitor(c: &Connection, project: i64, name: &str, domain: &str, days: Option<u64>) -> i64 {
    let target = Target::Http(HttpTarget::get(
        CheckUrl::parse(&format!("https://www.{domain}/")).unwrap(),
        Expect::Status,
        Duration::from_secs(10),
    ));
    let warn = days.map(|d| Duration::from_hours(d * 24));
    let m = NewMonitor::new(name, target, None)
        .unwrap()
        .with_domain(Some((DomainName::parse(domain).unwrap(), warn)))
        .unwrap();
    store::add(c, project, &m, 0).unwrap().id
}

/// Project 1 with a Slack channel and a monitor of `example.com` that
/// warns 30 days ahead.
pub(super) fn shop() -> Connection {
    let c = memory();
    let slack = Destination::Slack(CheckUrl::parse("https://hooks.example/x").unwrap());
    crate::alert::store::add(&c, Some(1), &slack, false, 0).unwrap();
    monitor(&c, 1, "api", "example.com", Some(30));
    c
}

pub(super) fn looked(
    c: &Connection,
    at: Timestamp,
    registration: Registration,
    wait: Option<Duration>,
) {
    let write = Write::Domain {
        name: "example.com".into(),
        at,
        registration,
        retry_after: wait,
    };
    apply(c, &write).unwrap();
}

fn failed() -> Registration {
    Registration::Failed(Failure::request("timeout".into()))
}

/// The state, date, `checked_at`, `next_at`, failures and error of the row
/// of `example.com`.
type Row = (
    String,
    Option<Timestamp>,
    Option<Timestamp>,
    Timestamp,
    i64,
    Option<String>,
);

fn row(c: &Connection) -> Row {
    c.query_row(
        "SELECT state,expires_at,checked_at,next_at,failures,error FROM rdap_domains
         WHERE name='example.com'",
        [],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        },
    )
    .unwrap()
}

/// The texts of `monitor.expiring` queued so far.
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

#[test]
fn an_answer_sets_the_next_lookup_a_day_or_a_week_ahead() {
    let c = shop();
    let at = ms("2026-12-01T00:00:00Z");
    looked(&c, at, Registration::NoData, None);
    assert_eq!(
        row(&c),
        ("no_data".into(), None, Some(at), at + 7 * DAY_MS, 0, None)
    );
    let unknown = Failure::unknown(&DomainName::parse("example.com").unwrap());
    looked(&c, at, Registration::Unknown(unknown), None);
    let text = "the registry does not know example.com";
    assert_eq!(
        row(&c),
        (
            "no_data".into(),
            None,
            Some(at),
            at + 7 * DAY_MS,
            0,
            Some(text.into())
        )
    );
    looked(&c, at, Registration::Expires(ms(ENDS)), None);
    assert_eq!(
        row(&c),
        ("ok".into(), Some(ms(ENDS)), Some(at), at + DAY_MS, 0, None)
    );
}

#[test]
fn no_data_keeps_a_date_still_ahead_and_asks_again_in_a_day() {
    let c = shop();
    let at = ms("2026-12-01T00:00:00Z");
    looked(&c, at, Registration::Expires(ms(ENDS)), None);
    // A registry may leave the event out for a while: the date stays, so
    // the domain still warns, and the next lookup is a day ahead.
    let later = at + DAY_MS;
    looked(&c, later, Registration::NoData, None);
    assert_eq!(
        row(&c),
        (
            "no_data".into(),
            Some(ms(ENDS)),
            Some(later),
            later + DAY_MS,
            0,
            None
        )
    );
    looked(&c, ms("2026-12-12T00:00:00Z"), Registration::NoData, None);
    assert_eq!(sent(&c).len(), 1);
    // A date that passed is dropped, and no data waits a week again.
    let past = ms(ENDS) + DAY_MS;
    looked(&c, past, Registration::NoData, None);
    assert_eq!(
        row(&c),
        (
            "no_data".into(),
            None,
            Some(past),
            past + 7 * DAY_MS,
            0,
            None
        )
    );
}

#[test]
fn a_lookup_comes_a_minute_into_the_last_day() {
    let c = shop();
    let ends = ms(ENDS);
    let into_last_day = ends - DAY_MS + 60_000;
    looked(
        &c,
        ends - DAY_MS - 6 * HOUR_MS,
        Registration::Expires(ends),
        None,
    );
    assert_eq!(row(&c).3, into_last_day);
    assert_eq!(sent(&c).len(), 1);
    // A failure's backoff is cut the same way; a `Retry-After` is not.
    looked(&c, ends - DAY_MS - 30 * 60_000, failed(), None);
    assert_eq!(row(&c).3, into_last_day);
    let at = ends - DAY_MS - 30 * 60_000;
    looked(&c, at, failed(), Some(Duration::from_hours(2)));
    assert_eq!(row(&c).3, at + 2 * HOUR_MS);
    // The lookup at that minute sends the warning "within a day", before
    // the date.
    looked(&c, into_last_day, Registration::Expires(ends), None);
    assert_eq!(row(&c).3, into_last_day + DAY_MS);
    assert_eq!(sent(&c).len(), 2);
    assert!(
        sent(&c)[1].contains("expires within a day"),
        "{:?}",
        sent(&c)
    );
}

#[test]
fn a_date_30_days_past_warns_no_more_as_the_sweep_drops_its_warnings() {
    let c = shop();
    let ends = ms(ENDS);
    // A day past, the date still warns.
    looked(&c, ends + DAY_MS, Registration::Expires(ends), None);
    assert_eq!(sent(&c).len(), 1);
    let mut at = ends + 61 * DAY_MS;
    for _ in 0..5 {
        super::cert_store::sweep(&c, at).unwrap();
        looked(&c, at, Registration::Expires(ends), None);
        at += DAY_MS;
    }
    assert_eq!(sent(&c).len(), 1);
}

#[test]
fn a_failed_lookup_warns_of_the_date_it_keeps() {
    let c = shop();
    looked(
        &c,
        ms("2026-12-01T00:00:00Z"),
        Registration::Expires(ms(ENDS)),
        None,
    );
    assert_eq!(sent(&c), [] as [&str; 0]);
    // The first lookup past the 30-day point fails: the stored date warns.
    looked(&c, ms("2026-12-12T00:00:00Z"), failed(), None);
    assert_eq!(sent(&c).len(), 1);
}

#[test]
fn the_monitor_with_the_earliest_warning_point_names_the_notice() {
    let c = shop();
    monitor(&c, 1, "www", "example.com", Some(45));
    // Past both points at once.
    looked(
        &c,
        ms("2026-12-15T00:00:00Z"),
        Registration::Expires(ms(ENDS)),
        None,
    );
    let sent = sent(&c);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].starts_with("[shop] www:"), "{sent:?}");
}

#[test]
fn a_project_being_removed_gets_no_warning() {
    let c = shop();
    c.execute_batch("INSERT INTO removed_projects(id,slug,removed_at) VALUES(1,'shop',0)")
        .unwrap();
    looked(
        &c,
        ms("2026-12-15T00:00:00Z"),
        Registration::Expires(ms(ENDS)),
        None,
    );
    let rows: i64 = c
        .query_row("SELECT count(*) FROM expiry_warnings", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 0);
    assert_eq!(sent(&c), [] as [&str; 0]);
}

#[test]
fn a_bootstrap_keeps_at_most_10_000_pairs() {
    let c = memory();
    let pairs = (0..10_001)
        .map(|n| (format!("e{n}"), "https://a.example/".to_owned()))
        .collect();
    apply(&c, &Write::Bootstrap { at: 1, pairs }).unwrap();
    let rows: i64 = c
        .query_row("SELECT count(*) FROM rdap_services", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 10_000);
}

#[test]
fn one_sweep_deletes_at_most_1_000_rows() {
    let c = shop();
    c.execute_batch(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<1001)
         INSERT INTO rdap_domains(name,state,next_at)
         SELECT 'gone'||i||'.example','pending',0 FROM n",
    )
    .unwrap();
    rdap_store::sweep(&c).unwrap();
    let left: i64 = c
        .query_row(
            "SELECT count(*) FROM rdap_domains WHERE name LIKE 'gone%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(left, 1);
}

#[test]
fn a_stored_service_url_is_checked_again_before_it_is_asked() {
    let c = memory();
    c.execute_batch(
        "INSERT INTO rdap_services(entry,url) VALUES('com','https://127.0.0.1/'),
         ('org','https://rdap.example.org/')",
    )
    .unwrap();
    let url = |name: &str| rdap_store::url(&c, &DomainName::parse(name).unwrap()).unwrap();
    assert_eq!(url("example.com"), None);
    assert_eq!(
        url("example.org").map(String::from),
        Some("https://rdap.example.org/domain/example.org".to_owned())
    );
}

#[test]
fn failures_back_off_1_2_4_8_and_16_hours_then_a_day() {
    let c = shop();
    let start = ms("2026-12-01T00:00:00Z");
    looked(&c, start, Registration::Expires(ms(ENDS)), None);
    let mut at = start + DAY_MS;
    let failed_from = at;
    let mut waits = Vec::new();
    for _ in 0..7 {
        looked(&c, at, failed(), None);
        let (state, expires, checked, next, _, error) = row(&c);
        assert_eq!(state, "failed");
        // The date of the last answer stays, so it still warns.
        assert_eq!(expires, Some(ms(ENDS)));
        // A run of failures keeps the time it began.
        assert_eq!(checked, Some(failed_from));
        assert_eq!(error.as_deref(), Some("timeout"));
        waits.push((next - at) / HOUR_MS);
        at = next;
    }
    assert_eq!(waits, [1, 2, 4, 8, 16, 24, 24]);
    assert_eq!(row(&c).4, 7);
    // An answer ends the run.
    looked(&c, at, Registration::Expires(ms(ENDS)), None);
    assert_eq!(row(&c).2, Some(at));
    assert_eq!(row(&c).4, 0);
    looked(&c, at, failed(), None);
    assert_eq!(row(&c).3 - at, HOUR_MS);
}

#[test]
fn a_retry_after_sets_the_wait_within_a_minute_and_a_day() {
    let c = shop();
    let at = ms("2026-12-01T00:00:00Z");
    for (wait, want) in [
        (Duration::from_secs(5), 60_000),
        (Duration::from_secs(600), 600_000),
        (Duration::from_hours(72), DAY_MS),
        (Duration::MAX, DAY_MS),
    ] {
        looked(&c, at, failed(), Some(wait));
        assert_eq!(row(&c).3 - at, want, "{wait:?}");
    }
}

#[test]
fn a_result_for_a_domain_the_sweep_deleted_writes_nothing() {
    let c = shop();
    c.execute_batch("UPDATE monitors SET domain=NULL,domain_expiry_s=NULL")
        .unwrap();
    rdap_store::sweep(&c).unwrap();
    for registration in [Registration::Expires(ms(ENDS)), failed()] {
        looked(&c, ms("2026-12-20T00:00:00Z"), registration, None);
    }
    let rows: i64 = c
        .query_row("SELECT count(*) FROM rdap_domains", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 0);
    assert_eq!(sent(&c), [] as [&str; 0]);
}

#[test]
fn the_sweep_deletes_only_the_domains_no_monitor_names() {
    let c = shop();
    monitor(&c, 1, "blog", "example.org", None);
    c.execute_batch(
        "INSERT INTO rdap_domains(name,state,next_at) VALUES('gone.example','pending',0)",
    )
    .unwrap();
    rdap_store::sweep(&c).unwrap();
    let names: Vec<String> = c
        .prepare("SELECT name FROM rdap_domains ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(names, ["example.com", "example.org"]);
}

#[test]
fn a_bootstrap_replaces_the_stored_pairs() {
    let c = memory();
    let pair = |e: &str, u: &str| (e.to_owned(), u.to_owned());
    let first = vec![
        pair("com", "https://a.example/"),
        pair("org", "https://b.example/"),
    ];
    apply(
        &c,
        &Write::Bootstrap {
            at: 1,
            pairs: first,
        },
    )
    .unwrap();
    let second = vec![pair("net", "https://c.example/")];
    apply(
        &c,
        &Write::Bootstrap {
            at: 2,
            pairs: second,
        },
    )
    .unwrap();
    let pairs: Vec<(String, String)> = c
        .prepare("SELECT entry,url FROM rdap_services ORDER BY entry")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(pairs, [pair("net", "https://c.example/")]);
    assert_eq!(rdap_store::bootstrap_at(&c).unwrap(), Some(2));
}

#[test]
fn a_domain_warns_once_per_project_and_stage() {
    let c = shop();
    // A second monitor of the project naming the domain, a nearer warning
    // point, and a third whose warning is off.
    monitor(&c, 1, "www", "example.com", Some(45));
    monitor(&c, 1, "quiet", "example.com", None);
    let (other, _) = crate::store::create_project(&c, "blog").unwrap();
    monitor(&c, other, "blog", "example.com", Some(30));
    let ends = Registration::Expires(ms(ENDS));
    looked(&c, ms("2026-11-20T00:00:00Z"), ends.clone(), None);
    assert_eq!(sent(&c), [] as [&str; 0]);
    // Past the 45-day point of `www`: one notice in project 1.
    looked(&c, ms("2026-11-30T00:00:00Z"), ends.clone(), None);
    looked(&c, ms("2026-12-12T00:00:00Z"), ends.clone(), None);
    // Slack gets the line and, for a domain, the hint on auto-renew.
    assert_eq!(
        sent(&c),
        [
            "[shop] www: domain example.com expires in 41 days (2027-01-10)\n\
          check the registrar's auto-renew, as many renew a domain only on the day it expires"
        ]
    );
    let rows: Vec<(i64, String, String, i64)> = c
        .prepare("SELECT project_id,what,subject,stage FROM expiry_warnings ORDER BY 1,4")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    // Project 2 warned too, from the second lookup past its point; it has
    // no channel, so its notice queues nothing.
    let domain = |p: i64| (p, "domain".to_owned(), "example.com".to_owned(), 1);
    assert_eq!(rows, [domain(1), domain(other)]);
    // The last day: the second stage, once.
    looked(&c, ms("2027-01-09T12:00:00Z"), ends.clone(), None);
    looked(&c, ms("2027-01-09T18:00:00Z"), ends, None);
    assert_eq!(sent(&c).len(), 2);
    assert!(
        sent(&c)[1].contains("expires within a day"),
        "{:?}",
        sent(&c)
    );
}

#[test]
fn a_renewed_domain_warns_again_at_its_new_point() {
    let c = shop();
    looked(
        &c,
        ms("2026-12-15T00:00:00Z"),
        Registration::Expires(ms(ENDS)),
        None,
    );
    let renewed = ms("2028-01-10T00:00:00Z");
    looked(
        &c,
        ms("2026-12-16T00:00:00Z"),
        Registration::Expires(renewed),
        None,
    );
    assert_eq!(sent(&c).len(), 1);
    looked(
        &c,
        ms("2027-12-20T00:00:00Z"),
        Registration::Expires(renewed),
        None,
    );
    assert_eq!(sent(&c).len(), 2);
    assert!(sent(&c)[1].contains("(2028-01-10)"), "{:?}", sent(&c));
}

#[test]
fn the_next_domain_is_the_one_due_soonest_that_a_live_monitor_names() {
    let c = shop();
    assert!(rdap_store::wanted(&c).unwrap());
    monitor(&c, 1, "blog", "example.org", None);
    c.execute_batch(
        "UPDATE rdap_domains SET next_at=5 WHERE name='example.org';
         UPDATE rdap_domains SET next_at=9 WHERE name='example.com';
         INSERT INTO rdap_domains(name,state,next_at) VALUES('gone.example','pending',1)",
    )
    .unwrap();
    assert_eq!(
        rdap_store::due(&c, 1).unwrap(),
        [("example.org".to_owned(), 5)]
    );
    assert_eq!(
        rdap_store::due(&c, 3).unwrap(),
        [("example.org".to_owned(), 5), ("example.com".to_owned(), 9)]
    );
    c.execute_batch("INSERT INTO removed_projects(id,slug,removed_at) VALUES(1,'shop',0)")
        .unwrap();
    assert_eq!(rdap_store::due(&c, 3).unwrap(), []);
    assert!(!rdap_store::wanted(&c).unwrap());
}
