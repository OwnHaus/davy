//! Migration 39, the domain columns of a monitor, the `pending` row of a
//! domain no monitor named before, and what `list` makes of each row of
//! `rdap_domains`.

use super::checkin_store_tests::memory;
use super::domain_store::{self, ListedDomain};
use super::expiry::{DEFAULT_DOMAIN, Registration};
use super::name::DomainName;
use super::rdap::Failure;
use super::{CheckUrl, Expect, NewMonitor, Target, http::HttpTarget, store};
use rusqlite::Connection;
use std::time::Duration;

const DAY: Duration = Duration::from_hours(24);

fn http(url: &str, domain: Option<(&str, Option<Duration>)>) -> NewMonitor {
    let target = Target::Http(HttpTarget::get(
        CheckUrl::parse(url).unwrap(),
        Expect::Status,
        Duration::from_secs(10),
    ));
    NewMonitor::new("api", target, None)
        .unwrap()
        .with_domain(domain.map(|(d, t)| (DomainName::parse(d).unwrap(), t)))
        .unwrap()
}

fn rows(c: &Connection, sql: &str) -> Vec<String> {
    c.prepare(sql)
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn listed(c: &Connection, id: i64) -> Option<ListedDomain> {
    store::one(c, id).unwrap().unwrap().domain
}

#[test]
fn migration_39_adds_the_domain_of_a_monitor_and_the_rdap_tables() {
    let c = memory();
    let version: i64 = c
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 45);
    assert_eq!(
        rows(
            &c,
            "SELECT name||' '||type FROM pragma_table_info('monitors')
             WHERE name IN ('domain','domain_expiry_s') ORDER BY cid"
        ),
        ["domain TEXT", "domain_expiry_s INTEGER"]
    );
    assert_eq!(
        rows(
            &c,
            "SELECT name FROM sqlite_schema WHERE name IN
             ('rdap_bootstrap','rdap_services','rdap_domains','rdap_domains_next','monitors_domain')
             ORDER BY name"
        ),
        [
            "monitors_domain",
            "rdap_bootstrap",
            "rdap_domains",
            "rdap_domains_next",
            "rdap_services"
        ]
    );
    // The index holds only the monitors that name a domain.
    assert_eq!(
        rows(
            &c,
            "SELECT sql FROM sqlite_schema WHERE name='monitors_domain'"
        ),
        ["CREATE INDEX monitors_domain ON monitors(domain) WHERE domain IS NOT NULL"]
    );
    // The bootstrap keeps the pairs it read, never the file's text.
    let columns = |table: &str| {
        rows(
            &c,
            &format!("SELECT name FROM pragma_table_info('{table}') ORDER BY cid"),
        )
    };
    assert_eq!(columns("rdap_bootstrap"), ["id", "fetched_at"]);
    assert_eq!(columns("rdap_services"), ["entry", "url"]);
    // One bootstrap row, and a state Davy writes.
    let insert = |sql: &str| c.execute(sql, []).is_ok();
    assert!(insert("INSERT INTO rdap_bootstrap VALUES(1,0)"));
    assert!(!insert("INSERT INTO rdap_bootstrap VALUES(2,0)"));
    assert!(!insert(
        "INSERT INTO rdap_domains(name,state,next_at) VALUES('example.com','bogus',0)"
    ));
}

#[test]
fn a_store_of_version_38_takes_migration_39_and_keeps_its_monitors() {
    let mut c = memory();
    let id = store::add(&c, 1, &http("https://example.com/", None), 0)
        .unwrap()
        .id;
    c.execute_batch(&format!(
        "{} {} {} {} {} PRAGMA user_version=38;",
        crate::alert::tracker::undo_through_rules(),
        crate::compare::rollup::UNDO,
        crate::issues::days::UNDO,
        super::maintenance_store::UNDO,
        domain_store::UNDO
    ))
    .unwrap();
    crate::store::init(&mut c).unwrap();
    let version: i64 = c
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 45);
    let m = store::one(&c, id).unwrap().unwrap();
    assert_eq!(
        (m.target.as_str(), m.domain),
        ("https://example.com/", None)
    );
}

#[test]
fn a_monitor_naming_a_domain_stores_it_and_a_pending_row_due_now() {
    let c = memory();
    let m = http(
        "https://api.example.com/",
        Some(("example.com", Some(DEFAULT_DOMAIN))),
    );
    let id = store::add(&c, 1, &m, 1_000).unwrap().id;
    let row: (String, i64) = c
        .query_row(
            "SELECT domain,domain_expiry_s FROM monitors WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(row, ("example.com".to_owned(), 30 * 86_400));
    assert_eq!(
        rows(
            &c,
            "SELECT name||' '||state||' '||next_at FROM rdap_domains"
        ),
        ["example.com pending 1000"]
    );
    assert_eq!(
        listed(&c, id),
        Some(ListedDomain {
            name: "example.com".to_owned(),
            expiry_s: Some(30 * 86_400),
            state: "pending",
            expires_at: None,
            error: None,
            registration: Registration::Pending,
        })
    );
    // A monitor without one lists none and adds no row.
    let other = store::add(&c, 1, &http("https://example.org/", None), 0)
        .unwrap()
        .id;
    assert_eq!(listed(&c, other), None);
    assert_eq!(rows(&c, "SELECT name FROM rdap_domains"), ["example.com"]);
}

#[test]
fn a_second_monitor_shares_the_row_and_keeps_what_the_registry_said() {
    let c = memory();
    let m = http("https://example.com/", Some(("example.com", Some(7 * DAY))));
    let first = store::add(&c, 1, &m, 0).unwrap().id;
    c.execute(
        "UPDATE rdap_domains SET state='ok',expires_at=5000,checked_at=1,next_at=9",
        [],
    )
    .unwrap();
    let second = store::add(&c, 1, &m, 2_000).unwrap().id;
    for id in [first, second] {
        let d = listed(&c, id).unwrap();
        assert_eq!(
            (d.state, d.expires_at, d.registration),
            ("ok", Some(5000), Registration::Expires(5000))
        );
    }
    let next: i64 = c
        .query_row("SELECT next_at FROM rdap_domains", [], |r| r.get(0))
        .unwrap();
    assert_eq!(next, 9);
}

#[test]
fn an_off_threshold_keeps_the_domain_with_no_seconds() {
    let c = memory();
    let m = http("https://example.com/", Some(("example.com", None)));
    let id = store::add(&c, 1, &m, 0).unwrap().id;
    let d = listed(&c, id).unwrap();
    assert_eq!((d.name.as_str(), d.expiry_s), ("example.com", None));
    assert_eq!(rows(&c, "SELECT name FROM rdap_domains"), ["example.com"]);
}

#[test]
fn each_stored_state_reads_as_its_registration() {
    let failed = |text: &str| Registration::Failed(Failure::stored(text.to_owned()));
    let cases = [
        (None, None, None, Registration::Pending),
        (Some("pending"), None, None, Registration::Pending),
        (Some("ok"), Some(7), None, Registration::Expires(7)),
        (Some("no_data"), None, None, Registration::NoData),
        (
            Some("no_data"),
            None,
            Some("the registry does not know a.example.com"),
            Registration::Unknown(Failure::stored(
                "the registry does not know a.example.com".to_owned(),
            )),
        ),
        (
            Some("failed"),
            None,
            Some("registry answered 503"),
            failed("registry answered 503"),
        ),
        (Some("failed"), None, None, failed("no reason stored")),
        (
            Some("ok"),
            None,
            None,
            failed("stored state cannot be read"),
        ),
        (
            Some("bogus"),
            Some(7),
            None,
            failed("stored state cannot be read"),
        ),
    ];
    for (state, expires_at, error, want) in cases {
        assert_eq!(
            domain_store::registration(state, expires_at, error.map(str::to_owned)),
            want,
            "{state:?}"
        );
    }
}

#[test]
fn a_failed_row_lists_its_error_and_no_date() {
    let c = memory();
    let m = http(
        "https://example.com/",
        Some(("example.com", Some(DEFAULT_DOMAIN))),
    );
    let id = store::add(&c, 1, &m, 0).unwrap().id;
    c.execute(
        "UPDATE rdap_domains SET state='failed',expires_at=5,error='registry answered 503'",
        [],
    )
    .unwrap();
    let d = listed(&c, id).unwrap();
    assert_eq!(
        (d.state, d.expires_at, d.error.as_deref()),
        ("failed", None, Some("registry answered 503"))
    );
    assert_eq!(
        serde_json::to_value(&d).unwrap(),
        serde_json::json!({
            "name": "example.com",
            "expiry_s": 2_592_000,
            "state": "failed",
            "expires_at": null,
            "error": "registry answered 503",
        })
    );
    assert_eq!(d.registration.to_string(), "failed: registry answered 503");
}
