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
        domain.map(|(d, t)| (DomainName::parse(d).unwrap(), t)),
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
        Some((&DomainName::parse("example.com").unwrap(), 30 * DAY))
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
fn a_domain_that_is_not_a_parent_of_the_host_is_refused() {
    let cases = [
        ("other.com", "api.example.com"),
        ("ample.com", "example.com"),
        ("api.example.com", "example.com"),
    ];
    for (domain, at) in cases {
        assert_eq!(
            expiry(None, Some((domain, 30 * DAY)), &host(at)),
            Err(format!(
                "{domain} is not {at} or a parent of it, name a parent or drop it with --no-domain"
            ))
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
    let domain = Some((DomainName::parse("example.com").unwrap(), 30 * DAY));
    assert_eq!(
        Expiry::new(Some(14 * DAY), domain, None),
        Err("the URL's host is not a DNS name, so it has no domain".into())
    );
    assert_eq!(
        Expiry::new(Some(14 * DAY), None, None).map(|e| e.tls()),
        Ok(Some(14 * DAY))
    );
}
