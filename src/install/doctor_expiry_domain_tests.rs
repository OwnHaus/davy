//! The domain part of `expiry`: each warning `docs/design.md` lists, the
//! nearest date when none applies, and the rows doctor reads from a data
//! directory.

use super::*;
use crate::install::doctor::{Status, not_ok, ok};
use crate::monitor::name::DomainName;
use crate::monitor::rdap::Failure;
use crate::monitor::{CheckUrl, Expect, NewMonitor, Target, http::HttpTarget};

const DAY: Timestamp = rdap_store::DAY_MS;

fn ms(s: &str) -> Timestamp {
    s.parse::<jiff::Timestamp>().unwrap().as_millisecond()
}

fn now() -> Timestamp {
    ms("2026-12-20T00:00:00Z")
}

fn naming(id: i64, name: &str, domain: &str, days: Option<u64>) -> Naming {
    Naming {
        id,
        name: name.into(),
        domain: domain.into(),
        warn: days.map(|d| Duration::from_hours(d * 24)),
    }
}

fn looked(name: &str, registration: Registration, checked_at: Timestamp) -> Looked {
    let expires_at = match registration {
        Registration::Expires(at) => Some(at),
        _ => None,
    };
    Looked {
        name: name.into(),
        registration,
        expires_at,
        checked_at: Some(checked_at),
    }
}

/// `example.com` named by monitor 1, warning 30 days ahead, ending
/// `ends`, with a bootstrap fetched a day ago.
fn one(ends: &str) -> Domains {
    Domains {
        monitors: vec![naming(1, "api", "example.com", Some(30))],
        looked: vec![looked(
            "example.com",
            Registration::Expires(ms(ends)),
            now() - DAY,
        )],
        bootstrap_at: Some(now() - DAY),
    }
}

#[test]
fn no_monitor_naming_a_domain_adds_nothing() {
    let domains = Domains {
        bootstrap_at: None,
        ..Domains::default()
    };
    assert_eq!(check(&domains, now()), Part::default());
}

#[test]
fn a_domain_past_its_warning_point_warns_with_the_days_left() {
    let part = check(&one("2027-01-10T00:00:00Z"), now());
    assert_eq!(
        part.warnings,
        ["monitor 1 (api): domain example.com expires in 21 days (2027-01-10)"]
    );
    assert_eq!(part.fixes.len(), 1);
    assert!(part.fixes[0].contains("auto-renew"), "{:?}", part.fixes);
    // A day before the point, and with the warning off: ok.
    let early = check(&one("2027-01-20T00:00:01Z"), now());
    assert_eq!(early.warnings, [] as [&str; 0]);
    assert_eq!(
        early.detail.as_deref(),
        Some(
            "every domain is before its warning point; the nearest is monitor 1 (api): \
             domain example.com expires in 31 days (2027-01-20)"
        )
    );
    let mut off = one("2027-01-10T00:00:00Z");
    off.monitors[0].warn = None;
    let part = check(&off, now());
    assert_eq!(part.warnings, [] as [&str; 0]);
    assert_eq!(
        part.detail.as_deref(),
        Some("no domain a monitor warns about has a date yet")
    );
}

#[test]
fn a_domain_without_data_warns() {
    let mut domains = one("2027-06-01T00:00:00Z");
    domains
        .monitors
        .push(naming(2, "blog", "example.org", Some(30)));
    domains
        .monitors
        .push(naming(3, "docs", "example.net", None));
    let unknown = Failure::unknown(&DomainName::parse("example.net").unwrap());
    domains.looked = vec![
        looked("example.net", Registration::Unknown(unknown), now()),
        looked("example.org", Registration::NoData, now()),
    ];
    let part = check(&domains, now());
    assert_eq!(
        part.warnings,
        [
            "domain example.net: the registry does not know example.net",
            "domain example.org: no data from the registry"
        ]
    );
    assert_eq!(part.fixes.len(), 1);
}

#[test]
fn lookups_failed_for_more_than_3_days_warn_with_the_last_error() {
    let mut domains = one("2027-06-01T00:00:00Z");
    let failed = Registration::Failed(Failure::request("timeout".into()));
    domains.looked[0] = looked("example.com", failed, now() - 3 * DAY);
    assert_eq!(check(&domains, now()).warnings, [] as [&str; 0]);
    domains.looked[0].checked_at = Some(now() - 4 * DAY);
    assert_eq!(
        check(&domains, now()).warnings,
        ["domain example.com: lookups have failed for 4 days: timeout"]
    );
}

#[test]
fn a_bootstrap_older_than_14_days_or_never_fetched_warns() {
    let mut domains = one("2027-06-01T00:00:00Z");
    domains.bootstrap_at = Some(now() - 14 * DAY);
    assert_eq!(check(&domains, now()).warnings, [] as [&str; 0]);
    domains.bootstrap_at = Some(now() - 15 * DAY);
    assert_eq!(
        check(&domains, now()).warnings,
        ["the RDAP bootstrap is 15 days old"]
    );
    domains.bootstrap_at = None;
    assert_eq!(
        check(&domains, now()).warnings,
        ["the RDAP bootstrap was never fetched, so no domain is looked up"]
    );
}

#[test]
fn doctor_reads_the_domains_of_live_projects_from_the_data_directory() {
    let data = crate::test_support::scratch("doctor-domain");
    let c = crate::store::open(&data).unwrap();
    crate::store::create_project(&c, "shop").unwrap();
    crate::store::create_project(&c, "gone").unwrap();
    for (project, name, domain) in [(1, "API", "example.com"), (2, "Gone", "gone.example")] {
        let target = HttpTarget::get(
            CheckUrl::parse(&format!("https://www.{domain}/")).unwrap(),
            Expect::Status,
            Duration::from_secs(30),
        );
        let m = NewMonitor::new(name, Target::Http(target), None)
            .unwrap()
            .with_domain(Some((
                DomainName::parse(domain).unwrap(),
                Some(Duration::from_hours(30 * 24)),
            )))
            .unwrap();
        crate::monitor::store::add(&c, project, &m, 0).unwrap();
    }
    c.execute(
        "UPDATE rdap_domains SET state='ok',expires_at=?1,checked_at=?2
         WHERE name='example.com'",
        [ms("2027-01-10T00:00:00Z"), now()],
    )
    .unwrap();
    c.execute_batch(
        "UPDATE rdap_domains SET state='no_data' WHERE name='gone.example';
         INSERT INTO removed_projects(id,slug,removed_at) VALUES(2,'gone',5);",
    )
    .unwrap();
    c.execute(
        "INSERT INTO rdap_bootstrap(id,fetched_at) VALUES(1,?1)",
        [now()],
    )
    .unwrap();
    drop(c);
    // The monitor of the removed project and its domain are left out.
    assert_eq!(
        super::super::expiry(&data, "DATA", now()),
        not_ok(
            "expiry",
            Status::Warn,
            "monitor 1 (API): domain example.com expires in 21 days (2027-01-10)",
            "renew each domain named at its registrar, or check that it renews on \
             auto-renew; the next lookup reads the new date within a day",
        )
    );
    std::fs::remove_dir_all(&data).unwrap();
}

#[test]
fn ok_names_the_nearest_certificate_and_the_nearest_domain() {
    let part = check(&one("2027-03-01T00:00:00Z"), now());
    assert_eq!(part.warnings, [] as [&str; 0]);
    let checked = super::super::check(&[], &one("2027-03-01T00:00:00Z"), now());
    assert_eq!(
        checked,
        ok(
            "expiry",
            "no monitor holds a certificate it warns about; every domain is before its \
             warning point; the nearest is monitor 1 (api): domain example.com expires in \
             71 days (2027-03-01)",
        )
    );
}
