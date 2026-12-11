//! The RDAP parser against answers captured from real registries in
//! `e2e/fixtures/rdap/`, and against answers made up to break each rule.

use super::expiry::Registration;
use super::name::DomainName;
use super::rdap::{
    Bootstrap, DATES, Failure, MAX_ANSWER, MAX_BOOTSTRAP, MAX_BOOTSTRAP_ENTRIES, registration,
};
use crate::test_support::fixture;

fn name(s: &str) -> DomainName {
    DomainName::parse(s).unwrap()
}

fn ms(s: &str) -> i64 {
    s.parse::<jiff::Timestamp>().unwrap().as_millisecond()
}

fn read(domain: &str, status: u16, file: &str) -> Registration {
    registration(&name(domain), status, &fixture(&format!("rdap/{file}")))
}

/// What a `200` with `body` says of `example.com`.
fn answer(body: &str) -> Registration {
    registration(&name("example.com"), 200, body.as_bytes())
}

fn failed(text: &str) -> Registration {
    Registration::Failed(Failure::stored(text.to_owned()))
}

/// `s` with spaces after it, `len` bytes in all, as a width in a format
/// string stops at 65,535.
fn padded(s: &str, len: usize) -> String {
    format!("{s}{}", " ".repeat(len - s.len()))
}

fn bootstrap(json: &str) -> Bootstrap {
    Bootstrap::parse(json.as_bytes()).unwrap()
}

fn url(b: &Bootstrap, domain: &str) -> Option<String> {
    b.url(&name(domain)).map(String::from)
}

#[test]
fn each_captured_answer_reads_as_its_registry_gave_it() {
    // A thin registry, which gives the dates and names the registrar.
    assert_eq!(
        read("example.com", 200, "example.com.json"),
        Registration::Expires(ms("2027-08-13T04:00:00Z"))
    );
    // A thick one, whose other events carry milliseconds.
    assert_eq!(
        read("iana.org", 200, "iana.org.json"),
        Registration::Expires(ms("2027-12-08T17:00:53Z"))
    );
    // A ccTLD registry, below the second level.
    assert_eq!(
        read("bbc.co.uk", 200, "bbc.co.uk.json"),
        Registration::Expires(ms("2034-12-13T03:49:48Z"))
    );
    // A ccTLD registry that leaves the expiration event out.
    assert_eq!(read("sidn.nl", 200, "sidn.nl.json"), Registration::NoData);
    // A 404 with an empty body, and one with the registry's own JSON,
    // which never reaches the text.
    let gone = "no-such-name-q7x2k9z4";
    for (domain, file) in [
        (format!("{gone}.com"), "not-found.com.json"),
        (format!("{gone}.co.uk"), "not-found.co.uk.json"),
    ] {
        let got = read(&domain, 404, file);
        assert_eq!(
            got,
            Registration::Unknown(Failure::stored(format!(
                "the registry does not know {domain}"
            )))
        );
        assert_eq!(
            got.to_string(),
            format!("the registry does not know {domain}")
        );
    }
}

#[test]
fn the_pairs_of_a_bootstrap_are_each_entry_with_its_service() {
    let b = bootstrap(
        r#"{"services":[
            [["com","net"],["https://rdap.example.org/com"]],
            [["co.uk"],["http://plain.example.org/","https://rdap.example.net:8443/uk/"]],
            [["xyz"],["https://127.0.0.1/"]]]}"#,
    );
    let pairs = [
        ("co.uk", "https://rdap.example.net:8443/uk/"),
        ("com", "https://rdap.example.org/com/"),
        ("net", "https://rdap.example.org/com/"),
    ];
    let want: Vec<_> = pairs
        .iter()
        .map(|(e, u)| ((*e).to_owned(), (*u).to_owned()))
        .collect();
    assert_eq!(b.pairs(), want);
}

#[test]
fn a_stored_service_url_passes_the_rules_of_the_bootstrap_again() {
    let ask =
        |service: &str| super::rdap::domain_url(service, &name("example.com")).map(String::from);
    let want = Some("https://rdap.example.org/v1/domain/example.com".to_owned());
    assert_eq!(ask("https://rdap.example.org/v1"), want);
    assert_eq!(ask("https://rdap.example.org/v1/"), want);
    for refused in [
        "http://rdap.example.org/",
        "https://127.0.0.1/",
        "https://localhost/",
        "https://[::1]/",
        "https://user@rdap.example.org/",
        "not a url",
    ] {
        assert_eq!(ask(refused), None, "{refused}");
    }
}

#[test]
fn the_suffixes_of_a_name_run_longest_first() {
    let n = name("a.b.example.co.uk");
    let got: Vec<_> = super::rdap::suffixes(&n).collect();
    assert_eq!(
        got,
        [
            "a.b.example.co.uk",
            "b.example.co.uk",
            "example.co.uk",
            "co.uk",
            "uk"
        ]
    );
}

#[test]
fn the_captured_bootstrap_names_the_service_of_each_top_level_domain() {
    let b = Bootstrap::parse(&fixture("rdap/bootstrap.json")).unwrap();
    let cases = [
        (
            "example.com",
            "https://rdap.verisign.com/com/v1/domain/example.com",
        ),
        (
            "api.example.net",
            "https://rdap.verisign.com/net/v1/domain/api.example.net",
        ),
        (
            "iana.org",
            "https://rdap.publicinterestregistry.org/rdap/domain/iana.org",
        ),
        ("bbc.co.uk", "https://rdap.nominet.uk/uk/domain/bbc.co.uk"),
        ("sidn.nl", "https://rdap.sidn.nl/domain/sidn.nl"),
        (
            "example.dev",
            "https://pubapi.registry.google/rdap/domain/example.dev",
        ),
    ];
    for (domain, want) in cases {
        assert_eq!(url(&b, domain).as_deref(), Some(want), "{domain}");
    }
    // kg and mg list only an http service, and zz is in no entry.
    for domain in ["example.kg", "example.mg", "example.zz"] {
        assert_eq!(url(&b, domain), None, "{domain}");
    }
}

#[test]
fn a_service_without_a_trailing_slash_gets_one_before_the_join() {
    let b = bootstrap(
        r#"{"services":[[["test"],["https://rdap.example.net/base"]],[["root"],["https://rdap.example.net"]],
           [["kept"],["https://rdap.example.net/v1/"]]]}"#,
    );
    // Without the `/`, a join would replace `base` with `domain`.
    assert_eq!(
        url(&b, "a.test").as_deref(),
        Some("https://rdap.example.net/base/domain/a.test")
    );
    assert_eq!(
        url(&b, "a.root").as_deref(),
        Some("https://rdap.example.net/domain/a.root")
    );
    assert_eq!(
        url(&b, "a.kept").as_deref(),
        Some("https://rdap.example.net/v1/domain/a.kept")
    );
}

#[test]
fn the_longest_suffix_on_a_label_boundary_wins() {
    for json in [
        r#"{"services":[[["uk"],["https://uk.example.net/"]],[["co.uk"],["https://co.example.net/"]]]}"#,
        r#"{"services":[[["co.uk"],["https://co.example.net/"]],[["uk"],["https://uk.example.net/"]]]}"#,
    ] {
        let b = bootstrap(json);
        assert_eq!(
            url(&b, "bbc.co.uk").as_deref(),
            Some("https://co.example.net/domain/bbc.co.uk")
        );
        assert_eq!(
            url(&b, "bbc.uk").as_deref(),
            Some("https://uk.example.net/domain/bbc.uk")
        );
        // `xco.uk` ends in the characters of `co.uk`, not on a label.
        assert_eq!(
            url(&b, "bbc.xco.uk").as_deref(),
            Some("https://uk.example.net/domain/bbc.xco.uk")
        );
    }
}

#[test]
fn only_an_https_service_is_used() {
    let b = bootstrap(
        r#"{"services":[[["both"],["http://plain.example.net/","https://tls.example.net/"]],
           [["plain"],["http://plain.example.net/"]],[["ftp"],["ftp://files.example.net/"]],
           [["none"],[]],[["Upper."],["https://upper.example.net/"]]]}"#,
    );
    assert_eq!(
        url(&b, "a.both").as_deref(),
        Some("https://tls.example.net/domain/a.both")
    );
    assert_eq!(url(&b, "a.plain"), None);
    assert_eq!(url(&b, "a.ftp"), None);
    assert_eq!(url(&b, "a.none"), None);
    // An entry is read in lowercase without a trailing dot.
    assert_eq!(
        url(&b, "a.upper").as_deref(),
        Some("https://upper.example.net/domain/a.upper")
    );
}

#[test]
fn a_bootstrap_over_1_mib_or_of_another_shape_is_refused() {
    let file = r#"{"services":[[["test"],["https://rdap.example.net/"]]]}"#;
    let at_cap = padded(file, MAX_BOOTSTRAP);
    assert_eq!(at_cap.len(), MAX_BOOTSTRAP);
    assert!(Bootstrap::parse(at_cap.as_bytes()).is_ok());
    let over = format!("{at_cap} ");
    assert_eq!(
        Bootstrap::parse(over.as_bytes()).map_err(|e| e.to_string()),
        Err("bootstrap over 1 MiB".to_owned())
    );
    for body in ["", "[]", r#"{"services":{}}"#, r#"{"services":[["test"]]}"#] {
        assert_eq!(
            Bootstrap::parse(body.as_bytes()).map_err(|e| e.to_string()),
            Err("bootstrap is not an RDAP bootstrap file".to_owned()),
            "{body}"
        );
    }
}

#[test]
fn an_answer_over_256_kib_fails() {
    let body = String::from_utf8(fixture("rdap/example.com.json")).unwrap();
    let at_cap = padded(&body, MAX_ANSWER);
    assert_eq!(at_cap.len(), MAX_ANSWER);
    assert_eq!(
        answer(&at_cap),
        Registration::Expires(ms("2027-08-13T04:00:00Z"))
    );
    assert_eq!(answer(&format!("{at_cap} ")), failed("answer over 256 KiB"));
}

#[test]
fn every_other_answer_fails_in_davys_words() {
    let domain = |ldh: &str, date: &str| {
        format!(
            r#"{{"objectClassName":"domain","ldhName":"{ldh}",
               "events":[{{"eventAction":"expiration","eventDate":"{date}"}}]}}"#
        )
    };
    let example = name("example.com");
    assert_eq!(
        registration(&example, 503, b"busy"),
        failed("registry answered 503")
    );
    assert_eq!(
        registration(&example, 429, b""),
        failed("registry answered 429")
    );
    assert_eq!(answer("not json"), failed("answer is not an RDAP domain"));
    assert_eq!(
        answer(r#"{"objectClassName":"entity","events":[]}"#),
        failed("answer is not an RDAP domain")
    );
    assert_eq!(
        answer(&domain("example.net", "2027-01-01T00:00:00Z")),
        failed("answer is for another domain")
    );
    assert_eq!(
        answer(&domain("example.com", "2027-01-01")),
        failed("expiration date is not a timestamp")
    );
    // One trailing dot is the root's, a second one makes another name.
    assert_eq!(
        answer(&domain("example.com..", "2027-01-01T00:00:00Z")),
        failed("answer is for another domain")
    );
    // The name in another case, with the root's dot, is the same name.
    assert_eq!(
        answer(&domain("Example.COM.", "2027-01-01T00:00:00Z")),
        Registration::Expires(ms("2027-01-01T00:00:00Z"))
    );
    // An answer without `ldhName` or events is a domain without a date.
    assert_eq!(
        answer(r#"{"objectClassName":"domain"}"#),
        Registration::NoData
    );
}

#[test]
fn of_several_expiration_events_the_earliest_counts() {
    let body = r#"{"objectClassName":"domain","events":[
        {"eventAction":"expiration","eventDate":"2028-01-01T00:00:00Z"},
        {"eventAction":"registration","eventDate":"1999-01-01T00:00:00Z"},
        {"eventAction":"expiration","eventDate":"2027-06-01T12:00:00+02:00"}]}"#;
    assert_eq!(
        answer(body),
        Registration::Expires(ms("2027-06-01T10:00:00Z"))
    );
}

#[test]
fn no_text_a_registry_wrote_reaches_a_failure() {
    let mark = "REGISTRY-WROTE-THIS";
    let answers = [
        (500, format!(r#"{{"title":"{mark}"}}"#)),
        (200, format!(r#"{{"objectClassName":"{mark}"}}"#)),
        (
            200,
            format!(r#"{{"objectClassName":"domain","ldhName":"{mark}.example"}}"#),
        ),
        (
            200,
            format!(
                r#"{{"objectClassName":"domain","events":[{{"eventAction":"expiration","eventDate":"{mark}"}}]}}"#
            ),
        ),
        (200, format!("{mark} {}", " ".repeat(MAX_ANSWER))),
        (200, format!("{{{mark}")),
    ];
    for (status, body) in answers {
        let got = registration(&name("example.com"), status, body.as_bytes());
        assert!(matches!(got, Registration::Failed(_)), "{got:?}");
        assert!(!got.to_string().contains(mark), "{got}");
    }
    let bodies = [format!("{{{mark}"), format!(r#"{{"services":"{mark}"}}"#)];
    for body in bodies {
        let got = Bootstrap::parse(body.as_bytes()).unwrap_err();
        assert!(!got.to_string().contains(mark), "{got}");
    }
}

/// An answer for `example.com` with these events.
fn with_events(events: &str) -> Registration {
    answer(&format!(
        r#"{{"objectClassName":"domain","ldhName":"example.com","events":{events}}}"#
    ))
}

fn expiring(date: &str) -> String {
    format!(r#"[{{"eventAction":"expiration","eventDate":"{date}"}}]"#)
}

#[test]
fn an_expiration_date_outside_1985_to_2200_is_no_data() {
    assert_eq!(
        DATES,
        ms("1985-01-01T00:00:00Z")..ms("2200-01-01T00:00:00Z")
    );
    // A date a registry writes for none, one past what an i64 of
    // nanoseconds holds, and one for never.
    for date in [
        "0001-01-01T00:00:00Z",
        "2262-04-12T00:00:00Z",
        "9999-12-31T23:59:59Z",
        "1984-12-31T23:59:59Z",
        "2200-01-01T00:00:00Z",
    ] {
        assert_eq!(with_events(&expiring(date)), Registration::NoData, "{date}");
    }
    for date in ["1985-01-01T00:00:00Z", "2199-12-31T23:59:59Z"] {
        assert_eq!(
            with_events(&expiring(date)),
            Registration::Expires(ms(date)),
            "{date}"
        );
    }
    // A date out of the window leaves the others to count.
    assert_eq!(
        with_events(
            r#"[{"eventAction":"expiration","eventDate":"0001-01-01T00:00:00Z"},
                {"eventAction":"expiration","eventDate":"2028-01-01T00:00:00Z"}]"#
        ),
        Registration::Expires(ms("2028-01-01T00:00:00Z"))
    );
    // A far date still has to be a date and a time with an offset.
    for date in ["9999-12-31", "9999-12-31T23:59:59", "9999-13-01T00:00:00Z"] {
        assert_eq!(
            with_events(&expiring(date)),
            failed("expiration date is not a timestamp"),
            "{date}"
        );
    }
}

#[test]
fn a_side_field_in_another_form_costs_no_date() {
    let date = r#"{"eventAction":"expiration","eventDate":"2028-01-01T00:00:00Z"}"#;
    let expires = Registration::Expires(ms("2028-01-01T00:00:00Z"));
    for other in [
        r#"{"eventAction":"last changed","eventDate":null}"#,
        r#"{"eventAction":"last changed"}"#,
        r#"{"eventDate":"2020-01-01T00:00:00Z"}"#,
        r#"{"eventAction":null,"eventDate":"2020-01-01T00:00:00Z"}"#,
        r#"{"eventAction":"expiration","eventDate":null}"#,
        r#"{"eventAction":"expiration"}"#,
    ] {
        assert_eq!(
            with_events(&format!("[{other},{date}]")),
            expires,
            "{other}"
        );
        assert_eq!(
            with_events(&format!("[{other}]")),
            Registration::NoData,
            "{other}"
        );
    }
    assert_eq!(with_events("null"), Registration::NoData);
    assert_eq!(
        answer(r#"{"objectClassName":"domain","ldhName":null}"#),
        Registration::NoData
    );
}

#[test]
fn one_byte_order_mark_before_the_answer_is_passed_over() {
    let body = String::from_utf8(fixture("rdap/example.com.json")).unwrap();
    assert_eq!(
        answer(&format!("\u{feff}{body}")),
        Registration::Expires(ms("2027-08-13T04:00:00Z"))
    );
    assert_eq!(
        answer(&format!("\u{feff}\u{feff}{body}")),
        failed("answer is not an RDAP domain")
    );
}

#[test]
fn only_the_expiration_event_counts() {
    assert_eq!(
        with_events(
            r#"[{"eventAction":"registrar expiration","eventDate":"2026-01-01T00:00:00Z"},
                {"eventAction":"expiration","eventDate":"2028-01-01T00:00:00Z"}]"#
        ),
        Registration::Expires(ms("2028-01-01T00:00:00Z"))
    );
    assert_eq!(
        with_events(
            r#"[{"eventAction":"registrar expiration","eventDate":"2026-01-01T00:00:00Z"}]"#
        ),
        Registration::NoData
    );
}

#[test]
fn only_200_carries_an_answer() {
    let body = fixture("rdap/example.com.json");
    for status in [201, 204, 206, 301, 304] {
        assert_eq!(
            registration(&name("example.com"), status, &body),
            failed(&format!("registry answered {status}")),
            "{status}"
        );
    }
}

#[test]
fn a_service_keeps_its_first_https_url_and_an_entry_its_first_service() {
    let b = bootstrap(
        r#"{"services":[[["one"],["https://first.example.net/","https://second.example.net/"]],
           [["dup"],["https://first.example.net/"]],[["dup"],["https://second.example.net/"]]]}"#,
    );
    assert_eq!(
        url(&b, "a.one").as_deref(),
        Some("https://first.example.net/domain/a.one")
    );
    assert_eq!(
        url(&b, "a.dup").as_deref(),
        Some("https://first.example.net/domain/a.dup")
    );
}

#[test]
fn a_service_on_an_address_a_special_name_or_with_a_user_is_refused() {
    let refused = [
        "https://user:pw@rdap.example.net/",
        "https://user@rdap.example.net/",
        "https://127.0.0.1/",
        "https://[::1]/",
        "https://2130706433/",
        "https://0x7f.1/",
        "https://169.254.169.254/",
        "https://localhost/",
        "https://rdap.localhost/",
        "https://rdap.internal/",
        "https://rdap.test/",
        "https://router.home.arpa/",
        "https://a*b.example.net/",
    ];
    for service in refused {
        let b = bootstrap(&format!(r#"{{"services":[[["com"],["{service}"]]]}}"#));
        assert_eq!(url(&b, "example.com"), None, "{service}");
    }
    // A refused URL leaves the next one of the service to count, and a
    // port may be given.
    let b = bootstrap(
        r#"{"services":[[["com"],["https://127.0.0.1/","https://rdap.example.net:8443/v1"]]]}"#,
    );
    assert_eq!(
        url(&b, "example.com").as_deref(),
        Some("https://rdap.example.net:8443/v1/domain/example.com")
    );
}

#[test]
fn an_entry_that_is_no_dns_name_is_left_out() {
    let b = bootstrap(
        r#"{"services":[[["","a*b","..","123","co.uk"],["https://rdap.example.net/"]]]}"#,
    );
    assert_eq!(
        url(&b, "bbc.co.uk").as_deref(),
        Some("https://rdap.example.net/domain/bbc.co.uk")
    );
    assert_eq!(b.entries(), 1);
}

#[test]
fn a_bootstrap_of_more_than_10000_services_entries_or_urls_is_refused() {
    let many = |n: usize, item: &str| vec![item; n].join(",");
    let service = r#"[["com"],["https://rdap.example.net/"]]"#;
    let files = |n: usize| {
        [
            format!(r#"{{"services":[{}]}}"#, many(n, service)),
            format!(
                r#"{{"services":[[[{}],["https://rdap.example.net/"]]]}}"#,
                many(n, r#""com""#)
            ),
            format!(
                r#"{{"services":[[["com"],[{}]]]}}"#,
                many(n, r#""https://rdap.example.net/""#)
            ),
        ]
    };
    for file in files(MAX_BOOTSTRAP_ENTRIES) {
        let b = Bootstrap::parse(file.as_bytes()).unwrap();
        assert_eq!(
            url(&b, "example.com").as_deref(),
            Some("https://rdap.example.net/domain/example.com")
        );
    }
    for file in files(MAX_BOOTSTRAP_ENTRIES + 1) {
        assert_eq!(
            Bootstrap::parse(file.as_bytes()).map_err(|e| e.to_string()),
            Err("bootstrap holds too many entries".to_owned())
        );
    }
}

#[test]
fn a_service_url_over_2048_bytes_is_dropped() {
    // A URL of `len` bytes: the host and a path of `a`s.
    let long = |len: usize| {
        let head = "https://rdap.example.net/";
        format!("{head}{}/", "a".repeat(len - head.len() - 1))
    };
    let at_cap = long(2048);
    let over = long(2049);
    let file = |u: &str| format!(r#"{{"services":[[["com"],["{u}"]]]}}"#);
    let b = Bootstrap::parse(file(&at_cap).as_bytes()).unwrap();
    assert_eq!(b.pairs(), [("com".to_owned(), at_cap.clone())]);
    let b = Bootstrap::parse(file(&over).as_bytes()).unwrap();
    assert_eq!(b.pairs(), []);
    // A stored row is held to the same cap.
    let ask = |service: &str| super::rdap::domain_url(service, &name("example.com"));
    assert!(ask(&at_cap).is_some());
    assert_eq!(ask(&over), None);
}
