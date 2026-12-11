use super::*;
use crate::monitor::{CheckUrl, Expect, NewMonitor, Target, http::HttpTarget, name::Host};

const DAY: Duration = Duration::from_hours(24);

fn ms(s: &str) -> Timestamp {
    s.parse::<jiff::Timestamp>().unwrap().as_millisecond()
}

fn held(id: i64, name: &str, url: &str, warn: Option<Duration>, to: &str) -> Held {
    Held {
        id,
        name: name.into(),
        url: Some(url.into()),
        tcp: None,
        warn,
        valid: (ms("2026-10-01T00:00:00Z"), ms(to)),
    }
}

/// 2026-12-20T00:00:00Z.
fn now() -> Timestamp {
    ms("2026-12-20T00:00:00Z")
}

const NOTE: &str = ". Note: monitor 2 (Blog) checks an http URL that ends on https, so its \
                    first request goes in the clear; its https URL checks the same site \
                    without it";

fn api() -> Held {
    held(
        1,
        "API",
        "https://api.example.com/",
        Some(14 * DAY),
        "2026-12-30T00:00:00Z",
    )
}

fn blog() -> Held {
    held(
        2,
        "Blog",
        "http://blog.example.com/",
        Some(14 * DAY),
        "2027-03-01T00:00:00Z",
    )
}

/// Warning off, and a day from its end.
fn off() -> Held {
    held(
        3,
        "Old",
        "https://old.example.com:8443/",
        None,
        "2026-12-21T00:00:00Z",
    )
}

#[test]
fn a_certificate_past_its_point_warns_with_the_days_left_and_the_note() {
    assert_eq!(
        check(&[api(), blog(), off()], &Domains::default(), now()),
        not_ok(
            "expiry",
            Status::Warn,
            format!(
                "monitor 1 (API): certificate for api.example.com expires in 10 days \
                 (2026-12-30){NOTE}"
            ),
            "renew each certificate named; the next check reads the new one",
        )
    );
    let late = held(
        4,
        "Shop",
        "https://shop.example:8443/",
        Some(DAY),
        "2026-12-18T12:00:00Z",
    );
    assert_eq!(
        check(&[api(), late], &Domains::default(), now()).detail,
        "monitor 1 (API): certificate for api.example.com expires in 10 days (2026-12-30); \
         monitor 4 (Shop): certificate for shop.example:8443 expired 1 day ago (2026-12-18)"
    );
}

#[test]
fn ok_names_the_nearest_certificate_it_warns_about_and_the_note() {
    assert_eq!(
        check(&[blog(), off()], &Domains::default(), now()),
        ok(
            "expiry",
            format!(
                "every certificate is before its warning point; the nearest is monitor 2 \
                 (Blog): certificate for blog.example.com expires in 71 days (2027-03-01){NOTE}"
            ),
        )
    );
    assert_eq!(
        check(&[off()], &Domains::default(), now()),
        ok("expiry", "no monitor holds a certificate it warns about")
    );
    assert_eq!(
        check(&[], &Domains::default(), now()),
        ok("expiry", "no monitor holds a certificate it warns about")
    );
}

#[test]
fn doctor_reads_the_certificates_of_live_projects_from_the_data_directory() {
    let data = crate::test_support::scratch("doctor-expiry");
    let c = crate::store::open(&data).unwrap();
    crate::store::create_project(&c, "shop").unwrap();
    crate::store::create_project(&c, "gone").unwrap();
    for (project, name, url) in [
        (1, "API", "https://api.example.com/"),
        (1, "Blog", "http://blog.example.com/"),
        (2, "Gone", "https://gone.example/"),
    ] {
        let target = HttpTarget::get(
            CheckUrl::parse(url).unwrap(),
            Expect::Status,
            Duration::from_secs(30),
        );
        let m = NewMonitor::new(name, Target::Http(target), None).unwrap();
        crate::monitor::store::add(&c, project, &m, 0).unwrap();
    }
    c.execute(
        "UPDATE monitors SET tls_valid_from=?1,tls_not_after=?2 WHERE name<>'Blog'",
        [ms("2026-10-01T00:00:00Z"), ms("2026-12-30T00:00:00Z")],
    )
    .unwrap();
    c.execute_batch("INSERT INTO removed_projects(id,slug,removed_at) VALUES(2,'gone',5)")
        .unwrap();
    drop(c);
    assert_eq!(
        expiry(&data, "DATA", now()).detail,
        "monitor 1 (API): certificate for api.example.com expires in 10 days (2026-12-30)"
    );
    std::fs::remove_dir_all(&data).unwrap();
    assert_eq!(
        expiry(&data, "DATA", now()),
        ok("expiry", "no monitor holds a certificate it warns about")
    );
}

/// A TCP monitor with TLS warns under its target, as its notice does, and
/// one whose host is an IPv6 address names it in brackets.
#[test]
fn doctor_reads_the_certificate_of_a_tcp_monitor_under_its_target() {
    let data = crate::test_support::scratch("doctor-expiry-tcp");
    let c = crate::store::open(&data).unwrap();
    crate::store::create_project(&c, "shop").unwrap();
    for (name, host, port) in [
        ("DB", "db.example.com", 5432),
        ("Cache", "2001:db8::1", 6379),
    ] {
        let target = Target::Tcp {
            host: Host::parse(host).unwrap(),
            port,
            tls: true,
            timeout: Duration::from_secs(10),
        };
        let m = NewMonitor::new(name, target, None).unwrap();
        crate::monitor::store::add(&c, 1, &m, 0).unwrap();
    }
    c.execute(
        "UPDATE monitors SET tls_valid_from=?1,tls_not_after=?2 WHERE name='DB'",
        [ms("2026-10-01T00:00:00Z"), ms("2026-12-22T00:00:00Z")],
    )
    .unwrap();
    c.execute(
        "UPDATE monitors SET tls_valid_from=?1,tls_not_after=?2 WHERE name='Cache'",
        [ms("2026-10-01T00:00:00Z"), ms("2027-03-01T00:00:00Z")],
    )
    .unwrap();
    drop(c);
    assert_eq!(
        expiry(&data, "DATA", now()).detail,
        "monitor 1 (DB): certificate for db.example.com:5432 expires in 2 days (2026-12-22)"
    );
    let c = crate::store::open(&data).unwrap();
    c.execute(
        "UPDATE monitors SET tls_valid_from=NULL WHERE name='DB'",
        [],
    )
    .unwrap();
    drop(c);
    assert_eq!(
        expiry(&data, "DATA", now()).detail,
        "every certificate is before its warning point; the nearest is monitor 2 (Cache): \
         certificate for [2001:db8::1]:6379 expires in 71 days (2027-03-01)"
    );
    std::fs::remove_dir_all(&data).unwrap();
}

/// Monitor 5, whose certificate never expires.
fn root() -> Held {
    Held {
        id: 5,
        name: "Root".into(),
        url: Some("https://root.example/".into()),
        tcp: None,
        warn: Some(14 * DAY),
        valid: (ms("2026-01-01T00:00:00Z"), cert::NO_EXPIRY),
    }
}

#[test]
fn a_certificate_that_never_expires_is_never_the_nearest() {
    assert_eq!(
        check(
            &[root(), api()],
            &Domains::default(),
            ms("2026-12-01T00:00:00Z")
        )
        .detail,
        "every certificate is before its warning point; the nearest is monitor 1 (API): \
         certificate for api.example.com expires in 29 days (2026-12-30)"
    );
    assert_eq!(
        check(&[root()], &Domains::default(), now()),
        ok(
            "expiry",
            "no certificate a monitor warns about ever expires"
        )
    );
}

/// The line `davy doctor` prints for [`root`]. It reads the same at any
/// time, so the test of the binary's path does not depend on its clock.
const ROOT_LINE: &str = "\nok    expiry    no certificate a monitor warns about ever expires\n";

#[tokio::test]
async fn doctor_checks_expiry_only_with_unstable_uptime() {
    let data = crate::test_support::scratch("doctor-gate");
    let c = crate::store::open(&data).unwrap();
    crate::store::create_project(&c, "shop").unwrap();
    let target = HttpTarget::get(
        CheckUrl::parse("https://root.example/").unwrap(),
        Expect::Status,
        Duration::from_secs(30),
    );
    let m = NewMonitor::new("Root", Target::Http(target), None).unwrap();
    crate::monitor::store::add(&c, 1, &m, 0).unwrap();
    c.execute(
        "UPDATE monitors SET tls_valid_from=?1,tls_not_after=?2",
        [ms("2026-01-01T00:00:00Z"), cert::NO_EXPIRY],
    )
    .unwrap();
    drop(c);
    let d = data.to_str().unwrap();
    let (_, without) = crate::test_support::doctor(&["--data", d]).await;
    let (_, with) = crate::test_support::doctor(&["--data", d, "--unstable-uptime"]).await;
    assert!(!without.contains(" expiry "), "{without}");
    assert!(with.contains(ROOT_LINE), "{with}");
    std::fs::remove_dir_all(&data).unwrap();
}
