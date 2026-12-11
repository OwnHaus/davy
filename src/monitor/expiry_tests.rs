use super::expiry::*;
use super::name::{DomainName, Host};
use std::time::Duration;

const DAY: Duration = Duration::from_hours(24);

fn expiry(
    tls: Option<Duration>,
    domain: Option<(&str, Duration)>,
    at: &Host,
) -> Result<Expiry, String> {
    Expiry::new(
        tls,
        domain.map(|(d, t)| (DomainName::parse(d).unwrap(), Some(t))),
        Some(at),
    )
}

fn host(s: &str) -> Host {
    Host::parse(s).unwrap()
}

#[test]
fn the_defaults_warn_14_days_before_a_certificate_and_30_before_a_domain() {
    assert_eq!(DEFAULT_TLS, 14 * DAY);
    assert_eq!(DEFAULT_DOMAIN, 30 * DAY);
    let defaults = expiry(
        Some(DEFAULT_TLS),
        Some(("example.com", DEFAULT_DOMAIN)),
        &host("api.example.com"),
    )
    .unwrap();
    assert_eq!(defaults.tls(), Some(14 * DAY));
    assert_eq!(
        defaults.domain(),
        Some((&DomainName::parse("example.com").unwrap(), Some(30 * DAY)))
    );
    let off = expiry(None, None, &host("192.0.2.1")).unwrap();
    assert_eq!((off.tls(), off.domain()), (None, None));
}

#[test]
fn a_threshold_is_1_to_90_days() {
    let api = host("api.example.com");
    for days in [1, 90] {
        assert!(expiry(Some(days * DAY), None, &api).is_ok());
        assert!(expiry(None, Some(("example.com", days * DAY)), &api).is_ok());
    }
    for wrong in [Duration::from_secs(86_399), 91 * DAY, Duration::ZERO] {
        assert_eq!(
            expiry(Some(wrong), None, &api),
            Err("the TLS expiry warning is 1 to 90 days ahead".into())
        );
        assert_eq!(
            expiry(None, Some(("example.com", wrong)), &api),
            Err("the domain expiry warning is 1 to 90 days ahead".into())
        );
    }
}

#[test]
fn an_off_domain_warning_keeps_the_domain_and_its_checks() {
    let name = || DomainName::parse("example.com").unwrap();
    let off = Expiry::new(None, Some((name(), None)), Some(&host("api.example.com"))).unwrap();
    assert_eq!(off.domain(), Some((&name(), None)));
    // Off is no threshold to check, but the name is still checked.
    assert_eq!(
        Expiry::new(None, Some((name(), None)), Some(&host("example.org"))),
        Err("example.com is not example.org or a parent of it".into())
    );
}

#[test]
fn a_domain_that_is_not_a_parent_of_the_host_is_refused() {
    let cases = [
        ("other.com", "api.example.com"),
        ("ample.com", "example.com"),
        ("api.example.com", "example.com"),
    ];
    for (domain, at) in cases {
        assert_eq!(
            expiry(None, Some((domain, 30 * DAY)), &host(at)),
            Err(format!("{domain} is not {at} or a parent of it"))
        );
    }
    assert_eq!(
        expiry(None, Some(("example.com", 30 * DAY)), &host("192.0.2.1")),
        Err("the host 192.0.2.1 is an IP address, which has no domain".into())
    );
    assert!(expiry(None, Some(("example.com", 30 * DAY)), &host("example.com")).is_ok());
}

#[test]
fn a_url_host_that_is_not_a_dns_name_takes_a_tls_warning_and_no_domain() {
    let domain = Some((DomainName::parse("example.com").unwrap(), Some(30 * DAY)));
    assert_eq!(
        Expiry::new(Some(14 * DAY), domain, None),
        Err("the URL's host is not a DNS name, so it has no domain".into())
    );
    assert_eq!(
        Expiry::new(Some(14 * DAY), None, None).map(|e| e.tls()),
        Ok(Some(14 * DAY))
    );
}

use super::checkin_store_tests::ms;

/// A certificate valid from `from` to `to`, in RFC 3339.
fn valid(from: &str, to: &str) -> (i64, i64) {
    (ms(from), ms(to))
}

#[test]
fn a_90_day_certificate_warns_14_days_ahead_and_once_more_a_day_ahead() {
    let v = valid("2026-10-01T00:00:00Z", "2026-12-30T00:00:00Z");
    assert_eq!(warns_at(v, DEFAULT_TLS), ms("2026-12-16T00:00:00Z"));
    let at = |t| stage(v, DEFAULT_TLS, ms(t));
    assert_eq!(at("2026-12-15T23:59:59.999Z"), Stage::Fine);
    assert_eq!(at("2026-12-16T00:00:00Z"), Stage::Near);
    assert_eq!(at("2026-12-29T00:00:00Z"), Stage::Near);
    assert_eq!(at("2026-12-29T00:00:00.001Z"), Stage::Last);
    assert_eq!(at("2026-12-31T00:00:00Z"), Stage::Last);
    assert_eq!(
        [Stage::Fine, Stage::Near, Stage::Last].map(Stage::row),
        [None, Some(1), Some(2)]
    );
}

#[test]
fn a_6_day_certificate_warns_36_hours_ahead() {
    let v = valid("2026-12-01T00:00:00Z", "2026-12-07T00:00:00Z");
    assert_eq!(warns_at(v, DEFAULT_TLS), ms("2026-12-05T12:00:00Z"));
    assert_eq!(
        stage(v, DEFAULT_TLS, ms("2026-12-05T11:59:59Z")),
        Stage::Fine
    );
    assert_eq!(
        stage(v, DEFAULT_TLS, ms("2026-12-05T12:00:00Z")),
        Stage::Near
    );
    assert_eq!(
        stage(v, DEFAULT_TLS, ms("2026-12-06T00:00:01Z")),
        Stage::Last
    );
}

#[test]
fn a_shorter_threshold_than_a_quarter_wins() {
    let v = valid("2026-01-01T00:00:00Z", "2027-01-01T00:00:00Z");
    assert_eq!(warns_at(v, 3 * DAY), ms("2026-12-29T00:00:00Z"));
}

#[test]
fn a_certificate_valid_under_4_days_warns_once_at_its_point() {
    let v = valid("2026-12-01T00:00:00Z", "2026-12-01T08:00:00Z");
    assert_eq!(warns_at(v, DEFAULT_TLS), ms("2026-12-01T06:00:00Z"));
    assert_eq!(
        stage(v, DEFAULT_TLS, ms("2026-12-01T05:59:59Z")),
        Stage::Fine
    );
    assert_eq!(
        stage(v, DEFAULT_TLS, ms("2026-12-01T06:00:00Z")),
        Stage::Last
    );
}

#[test]
fn a_certificate_that_never_expires_warns_no_sooner_than_9999() {
    let v = (ms("2026-01-01T00:00:00Z"), super::cert::NO_EXPIRY);
    assert_eq!(warns_at(v, DEFAULT_TLS), 253_401_091_199_000);
    assert_eq!(
        stage(v, DEFAULT_TLS, ms("9999-12-17T23:59:58Z")),
        Stage::Fine
    );
}

#[test]
fn dates_in_the_wrong_order_warn_at_not_after() {
    let v = valid("2026-12-10T00:00:00Z", "2026-12-01T00:00:00Z");
    assert_eq!(warns_at(v, DEFAULT_TLS), ms("2026-12-01T00:00:00Z"));
}

fn tcp(tls: bool) -> super::NewMonitor {
    let target = super::Target::Tcp {
        host: host("db.example.com"),
        port: 5432,
        tls,
        timeout: Duration::from_secs(10),
    };
    super::NewMonitor::new("db", target, None).unwrap()
}

/// `example.com` with the default 30 days.
fn example() -> (DomainName, Option<Duration>) {
    (DomainName::parse("example.com").unwrap(), Some(30 * DAY))
}

#[test]
fn a_new_certificate_threshold_keeps_the_domain() {
    let m = tcp(true)
        .with_domain(Some(example()))
        .unwrap()
        .with_tls_expiry(Some(7 * DAY))
        .unwrap();
    let expiry = m.expiry.unwrap();
    assert_eq!(expiry.tls(), Some(7 * DAY));
    assert_eq!(
        expiry.domain(),
        Some((&DomainName::parse("example.com").unwrap(), Some(30 * DAY)))
    );
}

#[test]
fn a_domain_keeps_the_certificate_threshold_and_a_monitor_without_both_has_no_expiry() {
    // A TCP check without TLS reads no certificate, and still warns of
    // its domain.
    let plain = tcp(false)
        .with_domain(Some(example()))
        .unwrap()
        .expiry
        .unwrap();
    assert_eq!((plain.tls(), plain.domain().is_some()), (None, true));
    assert_eq!(tcp(false).with_domain(None).unwrap().expiry, None);
    // One that reads a certificate keeps its warning with or without one.
    let tls = tcp(true).with_tls_expiry(Some(7 * DAY)).unwrap();
    for domain in [Some(example()), None] {
        let kept = tls
            .clone()
            .with_domain(domain.clone())
            .unwrap()
            .expiry
            .unwrap();
        assert_eq!(
            (kept.tls(), kept.domain().is_some()),
            (Some(7 * DAY), domain.is_some())
        );
    }
}
