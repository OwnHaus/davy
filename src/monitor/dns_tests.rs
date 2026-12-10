use super::dns::*;
use super::name::DnsName;

#[test]
fn a_record_type_is_one_of_six_in_any_case() {
    let cases = [
        ("a", RecordType::A, "A"),
        ("aaaa", RecordType::Aaaa, "AAAA"),
        ("CNAME", RecordType::Cname, "CNAME"),
        ("mx", RecordType::Mx, "MX"),
        ("NS", RecordType::Ns, "NS"),
        ("Txt", RecordType::Txt, "TXT"),
    ];
    for (given, record, shown) in cases {
        assert_eq!(RecordType::parse(given), Ok(record), "{given}");
        assert_eq!(record.as_str(), shown);
    }
    for refused in ["SRV", "PTR", "OPT", ""] {
        assert_eq!(
            RecordType::parse(refused),
            Err("the record type is one of A, AAAA, CNAME, MX, NS and TXT".into())
        );
    }
}

#[test]
fn reply_bytes_are_escaped_to_printable_ascii() {
    let text = Printable::escape(b"v=spf1 \\ \n\x1b\0<!channel>\xc3\xa9~\x7f");
    assert_eq!(
        text.as_str(),
        r"v=spf1 \\ \010\027\000<!channel>\195\169~\127"
    );
}

#[test]
fn a_written_value_is_read_back_and_escaped_again() {
    let parsed = |s: &str| Printable::parse(s).unwrap().to_string();
    assert_eq!(parsed(r"\065bc"), "Abc");
    assert_eq!(parsed("café"), r"caf\195\169");
    assert_eq!(parsed(r"caf\195\169"), r"caf\195\169");
    assert_eq!(parsed(r"a\\b"), r"a\\b");
    assert_eq!(parsed(r#"say \"hi\""#), r#"say "hi""#);
    assert_eq!(parsed(r"line\010break"), r"line\010break");
    let cases = [
        (r"\256", r"\256 is not a byte from \000 to \255"),
        (r"\25x", r"a \ before a digit starts three digits, as \010"),
        (r"\2", r"a \ before a digit starts three digits, as \010"),
        (r"ab\", r"a value ends in a lone \"),
    ];
    for (given, error) in cases {
        assert_eq!(Printable::parse(given), Err(error.into()), "{given}");
    }
}

#[test]
fn expected_values_are_normalized_per_type() {
    let shown = |record, s: &str| DnsValue::parse(record, s).unwrap().to_string();
    assert_eq!(shown(RecordType::A, "192.0.2.10"), "192.0.2.10");
    assert_eq!(
        shown(RecordType::Aaaa, "2001:0db8:0:0:0:0:0:1"),
        "2001:db8::1"
    );
    assert_eq!(
        DnsValue::parse(RecordType::Aaaa, "2001:0db8:0:0:0:0:0:1"),
        DnsValue::parse(RecordType::Aaaa, "2001:db8::1")
    );
    assert_eq!(
        shown(RecordType::Cname, "Edge.Example.NET."),
        "edge.example.net"
    );
    assert_eq!(shown(RecordType::Ns, "ns1.example.com"), "ns1.example.com");
    assert_eq!(
        shown(RecordType::Mx, "10  MX.example.com."),
        "10 mx.example.com"
    );
    assert_eq!(
        DnsValue::parse(RecordType::Mx, "0 mx.example.com"),
        Ok(DnsValue::Mx {
            preference: 0,
            exchange: DnsName::parse("mx.example.com").unwrap()
        })
    );
    assert_eq!(shown(RecordType::Txt, "v=spf1 -all"), "v=spf1 -all");
    assert_eq!(shown(RecordType::Txt, &"x".repeat(255)), "x".repeat(255));
}

#[test]
fn a_txt_value_is_the_strings_of_a_record_joined_up_to_1_kib() {
    let dkim = format!("v=DKIM1; k=rsa; p={}", "A".repeat(1006));
    assert_eq!(dkim.len(), 1024);
    assert_eq!(
        DnsValue::parse(RecordType::Txt, &dkim)
            .unwrap()
            .to_string()
            .len(),
        1024
    );
    assert_eq!(
        DnsValue::parse(RecordType::Txt, &format!("{dkim}A")),
        Err("an expected value holds 1 to 1024 bytes".into())
    );
    assert_eq!(
        DnsValue::parse(RecordType::Cname, &format!("{}.example", "a".repeat(250))),
        Err("an expected value holds 1 to 255 bytes".into())
    );
}

#[test]
fn a_null_mx_is_not_an_expected_value() {
    for given in ["0 .", "10 ."] {
        assert_eq!(
            DnsValue::parse(RecordType::Mx, given),
            Err("a null MX, as 0 ., is not an expected value".into()),
            "{given}"
        );
    }
}

#[test]
fn expected_values_refuse_what_their_type_cannot_hold() {
    let mx = "an MX record holds a preference and a name, as 10 mx.example.com";
    let preference = "an MX record holds a preference from 0 to 65535 before its name";
    let cases = [
        (RecordType::A, "", "an expected value holds 1 to 255 bytes"),
        (
            RecordType::Ns,
            &"x".repeat(256),
            "an expected value holds 1 to 255 bytes",
        ),
        (
            RecordType::A,
            "2001:db8::1",
            "an A record holds an IPv4 address: invalid IPv4 address syntax",
        ),
        (
            RecordType::Aaaa,
            "192.0.2.1",
            "an AAAA record holds an IPv6 address: invalid IPv6 address syntax",
        ),
        (RecordType::Mx, "mx.example.com", mx),
        (RecordType::Mx, "10 mx.example.com extra", mx),
        (RecordType::Mx, "65536 mx.example.com", preference),
        (RecordType::Mx, "+10 mx.example.com", preference),
        (RecordType::Mx, "-1 mx.example.com", preference),
        (
            RecordType::Cname,
            "192.0.2.1",
            "192.0.2.1 ends in a number, which reads as an IP address",
        ),
    ];
    for (record, given, error) in cases {
        assert_eq!(DnsValue::parse(record, given), Err(error.into()), "{given}");
    }
}

#[test]
fn a_check_expects_at_most_ten_values() {
    let ten: Vec<String> = (1..=10).map(|i| format!("192.0.2.{i}")).collect();
    let ten: Vec<&str> = ten.iter().map(String::as_str).collect();
    assert_eq!(DnsValue::parse_all(RecordType::A, &ten).unwrap().len(), 10);
    assert_eq!(DnsValue::parse_all(RecordType::A, &[]), Ok(Vec::new()));
    assert_eq!(
        DnsValue::parse_all(RecordType::A, &["192.0.2.1"; 11]),
        Err("11 expected values, at most 10".into())
    );
}

#[test]
fn a_value_given_twice_and_a_second_cname_are_refused() {
    assert_eq!(
        DnsValue::parse_all(RecordType::Aaaa, &["2001:db8::1", "2001:0db8:0:0:0:0:0:1"]),
        Err("the expected value 2001:db8::1 is given twice".into())
    );
    assert_eq!(
        DnsValue::parse_all(RecordType::Mx, &["10 MX.example.com.", "10 mx.example.com"]),
        Err("the expected value 10 mx.example.com is given twice".into())
    );
    assert_eq!(
        DnsValue::parse_all(RecordType::Txt, &["v=spf1", "V=SPF1"]).map(|v| v.len()),
        Ok(2)
    );
    assert_eq!(
        DnsValue::parse_all(RecordType::Cname, &["a.example.net", "b.example.net"]),
        Err("a name has one CNAME record, so a CNAME check expects one value".into())
    );
    assert_eq!(
        DnsValue::parse_all(RecordType::Cname, &["a.example.net"]).map(|v| v.len()),
        Ok(1)
    );
}

#[test]
fn a_resolver_is_an_address_with_port_53_by_default() {
    let resolver = |s: &str| parse_resolver(s).unwrap().to_string();
    assert_eq!(resolver("9.9.9.9"), "9.9.9.9:53");
    assert_eq!(resolver("9.9.9.9:5353"), "9.9.9.9:5353");
    assert_eq!(resolver("2620:fe::fe"), "[2620:fe::fe]:53");
    assert_eq!(resolver("[2620:fe::fe]:53"), "[2620:fe::fe]:53");
    assert_eq!(resolver("[2620:fe::fe]:5353"), "[2620:fe::fe]:5353");
    let written = "the resolver is an IP address and a port, as 9.9.9.9:53 or [2620:fe::fe]:53";
    let port = "the resolver's port is a number from 1 to 65535";
    let zone = "the resolver's address takes no zone, as %3 or %eth0";
    for (given, error) in [
        ("dns.quad9.net", written),
        ("dns.quad9.net:53", written),
        ("[2620:fe::fe]", written),
        ("[9.9.9.9]:53", written),
        ("2620:fe::fe:53:x", written),
        ("9.9.9.9:0", port),
        ("[::1]:0", port),
        ("9.9.9.9:99999", port),
        ("[2620:fe::fe]:65536", port),
        ("9.9.9.9:+53", port),
        ("9.9.9.9:", port),
        ("[fe80::1%3]:53", zone),
        ("fe80::1%eth0", zone),
        ("0.0.0.0", "0.0.0.0 is not the address of a resolver"),
        ("0.0.0.0:53", "0.0.0.0 is not the address of a resolver"),
        ("[::]:53", ":: is not the address of a resolver"),
    ] {
        assert_eq!(parse_resolver(given), Err(error.into()), "{given}");
    }
}
