use super::cert::{Certificate, MAX_DER, NO_EXPIRY, Served, Validity, of_answer, validity};
use super::tls_testing::{leaf, root, tlv, utc};
use crate::test_support::fixture;
use url::Url;

fn ms(at: &str) -> i64 {
    utc(at).as_millisecond()
}

fn valid(not_before: &str, not_after: &str) -> Validity {
    Validity {
        not_before: ms(not_before),
        not_after: ms(not_after),
    }
}

#[test]
fn the_dates_of_certificates_captured_from_real_servers_are_read() {
    let cases = [
        (
            "tls/ecdsa-90-days.der",
            Some(valid("2026-12-07T18:53:16", "2027-03-07T18:53:15")),
        ),
        (
            "tls/rsa-90-days.der",
            Some(valid("2026-11-21T00:50:22", "2027-02-19T00:50:21")),
        ),
        (
            "tls/rsa-198-days.der",
            Some(valid("2026-10-13T00:27:12", "2027-04-29T23:27:12")),
        ),
    ];
    for (path, want) in cases {
        assert_eq!(validity(&fixture(path)), want, "{path}");
    }
}

#[test]
fn a_date_from_2050_on_is_read_as_a_generalized_time() {
    let root = root("Davy Test Root");
    let after = leaf(
        &root,
        "a.example",
        "2049-12-31T23:59:59",
        "2050-03-30T12:00:00",
    );
    assert_eq!(
        validity(&after.der),
        Some(valid("2049-12-31T23:59:59", "2050-03-30T12:00:00"))
    );
    let holds = |time: &[u8]| after.der.windows(time.len()).any(|w| w == time);
    assert!(holds(b"\x17\x0d491231235959Z"));
    assert!(holds(b"\x18\x0f20500330120000Z"));
}

/// `der` with the first `from` in it replaced by `to`.
fn edited(der: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let at = der.windows(from.len()).position(|w| w == from).unwrap();
    [&der[..at], to, &der[at + from.len()..]].concat()
}

#[test]
fn anything_but_one_certificate_with_dates_in_order_is_refused() {
    let der = fixture("tls/ecdsa-90-days.der");
    let mut padded = der.clone();
    padded.resize(MAX_DER + 1, 0);
    let refused: [(&str, Vec<u8>); 12] = [
        ("empty", Vec::new()),
        ("garbage", b"not a certificate".to_vec()),
        ("truncated", der[..der.len() - 1].to_vec()),
        ("trailing byte", [der.as_slice(), &[0]].concat()),
        ("over 64 KiB", padded),
        ("month 13", edited(&der, b"261207", b"261307")),
        ("no Z", edited(&der, b"185316Z", b"1853160")),
        ("ends before it starts", edited(&der, b"270307", b"261206")),
        (
            "a length of four bytes",
            [&[0x30, 0x84], &der[2..]].concat(),
        ),
        (
            "an indefinite length",
            [&[0x30, 0x80], &der[4..], &[0, 0]].concat(),
        ),
        ("second 60", edited(&der, b"185316Z", b"185360Z")),
        (
            "fractional seconds",
            tbs(
                true,
                &[utc_time("300101000000Z"), general("20300401000000.5Z")],
            ),
        ),
    ];
    for (case, der) in refused {
        assert_eq!(validity(&der), None, "{case}");
    }
}

/// A certificate of the shape the parser reads, with a version when
/// `versioned` and `dates` as its validity. Nothing in it is signed, as
/// the parser checks no signature.
fn tbs(versioned: bool, dates: &[Vec<u8>]) -> Vec<u8> {
    let version = if versioned {
        tlv(0xa0, &tlv(0x02, &[0x02]))
    } else {
        Vec::new()
    };
    let empty = tlv(0x30, &[]);
    let tbs = [
        version,
        tlv(0x02, &[0x01]),
        empty.clone(),
        empty.clone(),
        tlv(0x30, &dates.concat()),
        empty.clone(),
    ]
    .concat();
    tlv(0x30, &[tlv(0x30, &tbs), empty, tlv(0x03, &[0])].concat())
}

fn utc_time(text: &str) -> Vec<u8> {
    tlv(0x17, text.as_bytes())
}

fn general(text: &str) -> Vec<u8> {
    tlv(0x18, text.as_bytes())
}

#[test]
fn a_certificate_of_version_1_is_read() {
    let dates = [utc_time("300101000000Z"), utc_time("300401000000Z")];
    let want = Some(Validity {
        not_before: 1_893_456_000_000,
        not_after: 1_901_232_000_000,
    });
    assert_eq!(validity(&tbs(false, &dates)), want);
    assert_eq!(validity(&tbs(true, &dates)), want);
}

#[test]
fn a_utc_time_from_year_50_is_in_the_1900s() {
    let dates = [utc_time("500101000000Z"), utc_time("491231235959Z")];
    assert_eq!(
        validity(&tbs(true, &dates)),
        Some(Validity {
            not_before: -631_152_000_000,
            not_after: 2_524_607_999_000,
        })
    );
}

#[test]
fn the_date_of_a_certificate_that_never_expires_is_read_as_no_expiry() {
    let dates = [utc_time("300101000000Z"), general("99991231235959Z")];
    let got = validity(&tbs(true, &dates)).unwrap();
    assert_eq!(got.not_after, 253_402_300_799_000);
    assert_eq!(got.not_after, NO_EXPIRY);
}

/// Only an answer from an `https` URL has a certificate of its own, and
/// one that verified but cannot be read is told apart from none.
#[test]
fn an_answer_has_a_certificate_only_over_https() {
    let der = fixture("tls/ecdsa-90-days.der");
    let mut large = der.clone();
    large.resize(MAX_DER + 1, 0);
    let read = |host: &str| {
        Certificate::Read(Served {
            host: host.into(),
            validity: valid("2026-12-07T18:53:16", "2027-03-07T18:53:15"),
        })
    };
    let cases: [(&str, Option<&[u8]>, Certificate); 7] = [
        (
            "https://api.example/health",
            Some(&der),
            read("api.example:443"),
        ),
        (
            "https://api.example:8443/",
            Some(&der),
            read("api.example:8443"),
        ),
        ("http://api.example/health", Some(&der), Certificate::None),
        ("http://api.example/health", None, Certificate::None),
        (
            "https://api.example/",
            Some(b"not a certificate"),
            Certificate::Unreadable,
        ),
        (
            "https://api.example/",
            Some(&large),
            Certificate::Unreadable,
        ),
        ("https://api.example/", None, Certificate::Unreadable),
    ];
    for (url, der, want) in cases {
        assert_eq!(of_answer(&Url::parse(url).unwrap(), der), want, "{url}");
    }
}
