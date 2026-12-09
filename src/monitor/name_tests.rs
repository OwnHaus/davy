use super::CheckUrl;
use super::name::*;
use std::net::{IpAddr, Ipv6Addr};

fn name(s: &str) -> String {
    DnsName::parse(s).unwrap().as_str().to_owned()
}

#[test]
fn a_dns_name_keeps_underscores_and_lowercases() {
    assert_eq!(name("_dmarc.example.com"), "_dmarc.example.com");
    assert_eq!(
        name("_acme-challenge.example.com"),
        "_acme-challenge.example.com"
    );
    assert_eq!(
        name("_25._tcp.Mail.Example.COM."),
        "_25._tcp.mail.example.com"
    );
    assert_eq!(name("localhost"), "localhost");
    let longest = format!("{0}.{0}.{0}.{1}", "a".repeat(63), "a".repeat(61));
    assert_eq!(name(&longest), longest);
}

#[test]
fn a_label_outside_ascii_goes_through_idna() {
    assert_eq!(name("bücher.example"), "xn--bcher-kva.example");
    assert_eq!(
        name("_dmarc.BÜCHER.example"),
        "_dmarc.xn--bcher-kva.example"
    );
}

#[test]
fn a_dns_name_refuses_what_is_not_one() {
    let labels = "each part of a DNS name holds 1 to 63 letters, digits, - and _, \
                  or a name IDNA turns into one";
    let length = "a DNS name holds 1 to 253 characters";
    let too_long = format!("{0}.{0}.{0}.{0}", "a".repeat(63));
    let cases = [
        ("", length),
        (".", length),
        (too_long.as_str(), length),
        ("a..b", labels),
        (".example.com", labels),
        ("ex ample.com", labels),
        ("ex*ample.com", labels),
        ("example.com/x", labels),
        ("a。b.example", labels),
        ("bü%63her.example", labels),
        ("b%C3%BCcher.example", labels),
    ];
    for (given, error) in cases {
        assert_eq!(DnsName::parse(given), Err(error.into()), "{given:?}");
    }
    assert_eq!(
        DnsName::parse(&format!("{}.com", "a".repeat(64))),
        Err(labels.into())
    );
}

#[test]
fn a_label_neither_starts_nor_ends_with_a_hyphen() {
    let cases = [
        ("xn--zz--", "the label xn--zz-- starts or ends with -"),
        ("-a.example.com", "the label -a starts or ends with -"),
        ("a-.example", "the label a- starts or ends with -"),
        ("api.-.example", "the label - starts or ends with -"),
    ];
    for (given, error) in cases {
        assert_eq!(DnsName::parse(given), Err(error.into()), "{given}");
        assert_eq!(DomainName::parse(given), Err(error.into()), "{given}");
    }
    assert_eq!(name("a-b.ex--ample.com"), "a-b.ex--ample.com");
}

#[test]
fn a_dns_name_that_ends_in_a_number_is_refused() {
    for (given, shown) in [
        ("127.1", "127.1"),
        ("0x7f.1", "0x7f.1"),
        ("192.0.2.1", "192.0.2.1"),
        ("example.0X7F", "example.0x7f"),
        ("2130706433", "2130706433"),
    ] {
        assert_eq!(
            DnsName::parse(given),
            Err(format!(
                "{shown} ends in a number, which reads as an IP address"
            ))
        );
    }
    assert_eq!(name("1.example.com"), "1.example.com");
    assert_eq!(name("example.0x7g"), "example.0x7g");
}

#[test]
fn a_host_is_an_address_or_a_dns_name() {
    let ip = |s: &str| Host::Ip(s.parse::<IpAddr>().unwrap());
    let cases = [
        ("192.0.2.1", ip("192.0.2.1")),
        ("2001:db8::1", ip("2001:db8::1")),
        ("[2001:db8::1]", ip("2001:db8::1")),
        (
            "DB.example.com",
            Host::Name(DnsName::parse("db.example.com").unwrap()),
        ),
    ];
    for (given, host) in cases {
        assert_eq!(Host::parse(given), Ok(host), "{given}");
    }
    assert_eq!(
        Host::parse("[192.0.2.1]"),
        Err("192.0.2.1 in brackets is not an IPv6 address: invalid IPv6 address syntax".into())
    );
    assert_eq!(
        Host::parse("[2001:db8::1]").unwrap().to_string(),
        "2001:db8::1"
    );
}

#[test]
fn a_host_that_could_reach_another_address_is_refused_or_read_as_that_address() {
    let labels = "each part of a DNS name holds 1 to 63 letters, digits, - and _, \
                  or a name IDNA turns into one";
    let number = |shown: &str| format!("{shown} ends in a number, which reads as an IP address");
    let cases = [
        ("１２７.１", Err(labels.to_owned())),
        ("example.１", Err(labels.to_owned())),
        ("０ｘ７ｆ.１", Err(labels.to_owned())),
        ("a．b.example", Err(labels.to_owned())),
        ("a｡b.example", Err(labels.to_owned())),
        ("127.0.0.1.", Err(number("127.0.0.1"))),
        ("0177.0.0.1", Err(number("0177.0.0.1"))),
        ("0x7f000001", Err(number("0x7f000001"))),
        ("example.0", Err(number("example.0"))),
        ("fe80::1%eth0", Err(labels.to_owned())),
        (
            "[fe80::1%eth0]",
            Err(
                "fe80::1%eth0 in brackets is not an IPv6 address: invalid IPv6 address syntax"
                    .to_owned(),
            ),
        ),
        (
            "::ffff:127.0.0.1",
            Ok(Host::Ip(IpAddr::V6(Ipv6Addr::new(
                0, 0, 0, 0, 0, 0xffff, 0x7f00, 1,
            )))),
        ),
    ];
    for (given, want) in cases {
        assert_eq!(Host::parse(given), want, "{given}");
    }
}

#[test]
fn a_tcp_target_is_a_host_and_a_port() {
    let parsed = |s: &str| {
        let (host, port) = Host::parse_with_port(s).unwrap();
        (host.to_string(), port)
    };
    assert_eq!(
        parsed("db.example.com:5432"),
        ("db.example.com".into(), 5432)
    );
    assert_eq!(parsed("192.0.2.1:22"), ("192.0.2.1".into(), 22));
    assert_eq!(parsed("[2001:db8::1]:65535"), ("2001:db8::1".into(), 65535));
    let written = "a TCP target is written as host:port, an IPv6 address as [::1]:port";
    let port = "the port is a number from 1 to 65535";
    let cases = [
        ("db.example.com", written),
        ("2001:db8::1:5432", written),
        ("db.example.com:0", port),
        ("db.example.com:65536", port),
        ("db.example.com:+80", port),
        ("db.example.com:", port),
        ("db.example.com:http", port),
        ("[::1]:0", port),
    ];
    for (given, error) in cases {
        assert_eq!(Host::parse_with_port(given), Err(error.into()), "{given}");
    }
}

#[test]
fn the_host_of_a_url_is_read_after_the_url_parser() {
    let host = |s: &str| {
        Host::of_url(&CheckUrl::parse(s).unwrap())
            .unwrap()
            .to_string()
    };
    assert_eq!(host("https://API.Example.com/health"), "api.example.com");
    assert_eq!(host("https://bücher.example/"), "xn--bcher-kva.example");
    assert_eq!(host("http://192.0.2.1:8080/"), "192.0.2.1");
    assert_eq!(host("http://[2001:db8::1]/"), "2001:db8::1");
}

#[test]
fn a_url_host_that_is_not_a_dns_name_fails_after_the_url_parser_took_it() {
    let labels = "each part of a DNS name holds 1 to 63 letters, digits, - and _, \
                  or a name IDNA turns into one";
    let long = format!("https://{}.example/", "a".repeat(64));
    let cases = [
        ("https://a*b.example/", labels),
        ("https://ex!ample.com/", labels),
        (long.as_str(), labels),
        ("https://example.com../", labels),
    ];
    for (given, error) in cases {
        let url = CheckUrl::parse(given).unwrap();
        assert_eq!(Host::of_url(&url), Err(error.into()), "{given}");
    }
}

#[test]
fn a_registered_domain_has_two_labels_and_no_underscore() {
    let domain = |s: &str| DomainName::parse(s).unwrap().to_string();
    assert_eq!(domain("Example.COM."), "example.com");
    assert_eq!(domain("shop.example.co.uk"), "shop.example.co.uk");
    let cases = [
        (
            "_dmarc.example.com",
            "_dmarc.example.com holds _, which no registered domain does",
        ),
        (
            "ex_ample.com",
            "ex_ample.com holds _, which no registered domain does",
        ),
        (
            "com",
            "com is one label, a registered domain has two or more",
        ),
        (
            "127.1",
            "127.1 ends in a number, which reads as an IP address",
        ),
    ];
    for (given, error) in cases {
        assert_eq!(DomainName::parse(given), Err(error.into()), "{given}");
    }
}

#[test]
fn a_domain_covers_its_host_and_the_names_under_it() {
    let covers = |domain: &str, host: &str| {
        DomainName::parse(domain)
            .unwrap()
            .covers(&Host::parse(host).unwrap())
    };
    assert!(covers("example.com", "example.com"));
    assert!(covers("example.com", "api.shop.example.com"));
    assert!(covers("shop.example.com", "api.shop.example.com"));
    assert!(!covers("ample.com", "example.com"));
    assert!(!covers("shop.example.com", "example.com"));
    assert!(!covers("other.com", "api.example.com"));
    assert!(!covers("example.com", "192.0.2.1"));
}
